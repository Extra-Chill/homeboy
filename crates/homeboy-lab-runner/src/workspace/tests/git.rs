use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::git;
use crate::workspace::git::{
    git_bundle_install_command, git_snapshot, hydrate_controller_bundle_objects,
    hydrate_controller_bundle_range, materialize_git_command, ref_has_missing_objects,
    BundleTransfer,
};
use crate::workspace::sync::{sync_workspace, workspace_metadata_file};
use crate::workspace::types::{RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOptions};

#[test]
fn changed_since_private_origin_without_controller_closure_falls_back_to_snapshot() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        // Initialize the bare origin on `main` so its HEAD symref matches the
        // author's branch; without it git falls back to the host default branch
        // (often `master`), breaking base-ref resolution against the origin.
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        fs::write(author.path().join("base-only.txt"), "base\n").expect("write base file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "base"]);
        let base = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        let base_blob =
            homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD:base-only.txt"]);
        fs::remove_file(author.path().join("base-only.txt")).expect("remove base file");
        fs::write(author.path().join("file.txt"), "head\n").expect("write head file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "head"]);
        let head = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        git(author.path(), &["checkout", "-b", "unrelated", &base]);
        fs::write(author.path().join("unrelated.txt"), "unrelated\n")
            .expect("write unrelated file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "unrelated"]);
        let unrelated = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        git(author.path(), &["checkout", &head]);
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        git(author.path(), &["push", "origin", "main", "unrelated"]);
        git(
            source.path(),
            &[
                "clone",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        assert!(
            homeboy_test_support::git::output(
                source.path(),
                &["rev-list", "--objects", "--missing=print", &base]
            )
            .contains(&format!("?{base_blob}")),
            "the partial source fixture must omit the base-only blob"
        );
        git(
            source.path(),
            &[
                "fetch",
                "origin",
                "refs/heads/unrelated:refs/remotes/origin/unrelated",
            ],
        );
        git(source.path(), &["remote", "rename", "origin", "controller"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://127.0.0.1:1/example-org/private-source.git",
            ],
        );
        git(source.path(), &["commit-graph", "write", "--reachable"]);
        assert!(
            source
                .path()
                .join(".git/objects/info/commit-graph")
                .exists(),
            "the fixture must retain a commit graph after its objects are removed"
        );
        crate::create(
            &format!(
                r#"{{"id":"lab-local-git-bundle","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let args = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "retry".to_string(),
            "--changed-since".to_string(),
            base.clone(),
        ];
        let changed_since = crate::prepare_git_lab_offload_changed_since(&args, source.path())
            .expect("preflight must resolve the local base without probing private origin");
        assert_eq!(changed_since.resolved_base.as_deref(), Some(base.as_str()));
        assert!(changed_since.git_fetch_refs.is_empty());

        remove_local_packs(source.path());
        assert!(
            git_without_lazy_fetch(
                source.path(),
                &["cat-file", "-e", &format!("{base}^{{commit}}")]
            )
            .is_err(),
            "the fixture must leave a commit-graph entry whose object is absent locally"
        );
        assert!(
            git_without_lazy_fetch(
                source.path(),
                &["cat-file", "-e", &format!("{unrelated}^{{commit}}")],
            )
            .is_err(),
            "the fixture must leave unrelated promisor objects absent locally"
        );

        let sync_options = RunnerWorkspaceSyncOptions {
            path: source.path().display().to_string(),
            mode: RunnerWorkspaceSyncMode::Git,
            // The runner first attempts its normal clone. The inaccessible
            // origin then exposes the unavailable controller object closure.
            controller_routed_git: false,
            changed_since_base: changed_since.resolved_base,
            git_fetch_refs: Vec::new(),
            snapshot_includes: Vec::new(),
            exact_snapshot: false,
            allow_dirty_lab_workspace: false,
            validation_dependency_ids: None,
            run_isolation_token: None,
        };
        let sync_result = sync_workspace(
            "lab-local-git-bundle",
            sync_options,
            &crate::WorkspaceControl::default(),
        );

        let (output, exit_code) = sync_result.expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Snapshot);
        assert_eq!(output.current_workspace.local_path, output.local_path);
        assert_eq!(output.current_workspace.remote_path, output.remote_path);
        assert_eq!(
            output.current_workspace.sync_mode,
            RunnerWorkspaceSyncMode::Snapshot
        );
        assert!(output.current_workspace.materialized);
        assert_eq!(
            output
                .materialization_plan
                .actual_materialization_mode
                .as_deref(),
            Some("filesystem_snapshot")
        );
        assert_eq!(
            output.materialization_plan.fallback_reason.as_deref(),
            Some("controller_git_object_closure_unavailable")
        );
        assert_eq!(
            output
                .materialization_plan
                .declared_inputs
                .requested_changed_since_base
                .as_deref(),
            Some(base.as_str())
        );
        assert!(output
            .materialization_plan
            .declared_inputs
            .changed_since_base
            .is_none());
        let remote = Path::new(&output.remote_path);
        assert!(!remote.join(".git").exists());
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).expect("read synced file"),
            "head\n"
        );
        assert!(
            git_without_lazy_fetch(
                source.path(),
                &["cat-file", "-e", &format!("{unrelated}^{{commit}}")],
            )
            .is_err(),
            "the controller must not hydrate unrelated refs"
        );
    });
}

#[test]
fn changed_since_promisor_base_without_controller_closure_falls_back_to_snapshot() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        fs::write(author.path().join("base-only.txt"), "base\n").expect("write base file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "base"]);
        let base = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        let base_blob =
            homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD:base-only.txt"]);
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        // Only the base is ever pushed. The head commit stays local-only.
        git(author.path(), &["push", "origin", "main"]);

        // Partial clone of the pushed base into the controller source checkout.
        git(
            source.path(),
            &[
                "clone",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        // Create a NEW commit locally and never push it — this is the clean
        // worktree HEAD that a changed-since run selects. It is fully present in
        // the local object database but absent from the promisor remote. The
        // head drops `base-only.txt` so the working tree no longer needs the
        // promisor blob, letting the fixture evict it below. (#8309)
        fs::remove_file(source.path().join("base-only.txt")).expect("remove base file");
        fs::write(source.path().join("file.txt"), "head\n").expect("write head file");
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-m", "local-only head"]);
        let head = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
        assert_ne!(head, base, "the head must be a distinct local-only commit");

        // Point origin at an unreachable URL so materialization must use the
        // controller bundle fallback rather than a network clone.
        git(source.path(), &["remote", "rename", "origin", "controller"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://127.0.0.1:1/example-org/private-source.git",
            ],
        );
        // Retain a commit-graph so a stale promisor entry survives pack removal.
        git(source.path(), &["commit-graph", "write", "--reachable"]);

        crate::create(
            &format!(
                r#"{{"id":"lab-local-only-head","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        // Evict the promisor packs so the base blob is genuinely absent locally.
        // The unavailable closure must fall back to the authoritative working tree.
        remove_local_packs(source.path());
        assert!(
            git_without_lazy_fetch(source.path(), &["cat-file", "-e", &base_blob]).is_err(),
            "the fixture must omit the promised base blob locally"
        );
        assert!(
            git_without_lazy_fetch(
                source.path(),
                &["cat-file", "-e", &format!("{head}^{{commit}}")]
            )
            .is_ok(),
            "the local-only head must remain fully present after pack eviction"
        );

        let sync_result = sync_workspace(
            "lab-local-only-head",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: false,
                changed_since_base: Some(base.clone()),
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        );

        let (output, exit_code) = sync_result
            .expect("a local-only head over an unavailable promisor base must materialize");
        assert_eq!(exit_code, 0);

        let remote = Path::new(&output.remote_path);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Snapshot);
        assert_eq!(
            output.materialization_plan.fallback_reason.as_deref(),
            Some("controller_git_object_closure_unavailable")
        );
        assert_eq!(
            output
                .materialization_plan
                .declared_inputs
                .requested_changed_since_base
                .as_deref(),
            Some(base.as_str())
        );
        assert!(output
            .materialization_plan
            .declared_inputs
            .changed_since_base
            .is_none());
        assert!(output
            .materialization_plan
            .declared_inputs
            .git_fetch_refs
            .is_empty());
        assert!(!remote.join(".git").exists());
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).expect("read synced file"),
            "head\n"
        );
    });
}

#[test]
fn ref_missing_object_probe_skips_a_fully_local_commit_but_flags_an_evicted_base() {
    let author = tempfile::tempdir().expect("author tempdir");
    let source = tempfile::tempdir().expect("source tempdir");
    git(author.path(), &["init", "-b", "main"]);
    git(author.path(), &["config", "user.email", "test@example.com"]);
    git(author.path(), &["config", "user.name", "Test User"]);
    fs::write(author.path().join("base-only.txt"), "base\n").expect("write base file");
    git(author.path(), &["add", "."]);
    git(author.path(), &["commit", "-m", "base"]);

    // Clone, then author a new local-only commit that drops the base file.
    git(
        source.path(),
        &["clone", &format!("file://{}", author.path().display()), "."],
    );
    git(source.path(), &["config", "user.email", "test@example.com"]);
    git(source.path(), &["config", "user.name", "Test User"]);
    let base = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
    fs::remove_file(source.path().join("base-only.txt")).expect("remove base file");
    fs::write(source.path().join("file.txt"), "head\n").expect("write head file");
    git(source.path(), &["add", "-A"]);
    git(source.path(), &["commit", "-m", "local-only head"]);
    let head = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);

    // A fully-local commit has a complete object closure: it must be skipped so
    // the promisor remote is never asked for an unpushed commit. (#8309)
    assert!(
        !ref_has_missing_objects(source.path(), &head).expect("probe local-only head"),
        "a fully-local commit must report no missing objects"
    );

    // Evict packs so the base commit's objects are absent locally; the probe
    // must flag it so the promisor fetch still hydrates the promised base.
    remove_local_packs(source.path());
    git(source.path(), &["config", "remote.origin.promisor", "true"]);
    assert!(
        ref_has_missing_objects(source.path(), &base).expect("probe evicted base"),
        "a ref whose objects were evicted must report missing objects"
    );
}

#[test]
fn missing_object_probe_fails_closed_for_generic_rev_list_errors() {
    let source = tempfile::tempdir().expect("source tempdir");
    git(source.path(), &["init"]);
    git(source.path(), &["config", "user.email", "test@example.com"]);
    git(source.path(), &["config", "user.name", "Test User"]);
    fs::write(source.path().join("file.txt"), "content\n").expect("write source file");
    git(source.path(), &["add", "."]);
    git(source.path(), &["commit", "-m", "initial"]);
    git(
        source.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/source.git",
        ],
    );
    git(source.path(), &["config", "remote.origin.promisor", "true"]);

    let error = ref_has_missing_objects(source.path(), "not-a-valid-ref")
        .expect_err("an invalid rev-list ref is not missing-object evidence");

    assert!(error
        .message
        .contains("probe controller bundle ref objects failed"));
    assert!(error.details["reason"].is_null());
}

fn remove_local_packs(path: &Path) {
    let pack_dir = path.join(".git/objects/pack");
    for entry in fs::read_dir(pack_dir).expect("read object pack directory") {
        let entry = entry.expect("read object pack entry");
        fs::remove_file(entry.path()).expect("remove local object pack entry");
    }
}

fn git_without_lazy_fetch(path: &Path, args: &[&str]) -> std::result::Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(path)
        .output()
        .expect("run git without lazy fetch");
    output
        .status
        .success()
        .then_some(())
        .ok_or_else(|| String::from_utf8_lossy(&output.stderr).to_string())
}

#[test]
fn git_materialization_keeps_homeboy_state_outside_checkout_and_refuses_dirty_state() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        git(source.path(), &["init"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        fs::write(source.path().join("file.txt"), "base\n").expect("write file");
        git(source.path(), &["add", "."]);
        git(source.path(), &["commit", "-m", "base"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                &source.path().display().to_string(),
            ],
        );

        crate::create(
            &format!(
                r#"{{"id":"lab-local-generated-homeboy","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let sync = || {
            sync_workspace(
                "lab-local-generated-homeboy",
                RunnerWorkspaceSyncOptions {
                    path: source.path().display().to_string(),
                    mode: RunnerWorkspaceSyncMode::Git,
                    controller_routed_git: false,
                    changed_since_base: None,
                    git_fetch_refs: Vec::new(),
                    snapshot_includes: Vec::new(),
                    exact_snapshot: false,
                    allow_dirty_lab_workspace: false,
                    validation_dependency_ids: None,
                    run_isolation_token: None,
                },
                &crate::WorkspaceControl::default(),
            )
        };

        let (output, exit_code) = sync().expect("initial sync workspace");
        assert_eq!(exit_code, 0);
        let remote = Path::new(&output.remote_path);
        // Homeboy writes nothing into the checkout: runner metadata lives in
        // the sibling state directory, so no `.homeboy` path exists to ignore.
        assert!(!remote.join(".homeboy").exists());
        assert!(workspace_metadata_file(&remote).is_file());

        let (output, exit_code) = sync().expect("clean re-sync");
        assert_eq!(exit_code, 0);
        let remote = Path::new(&output.remote_path);
        assert!(!remote.join(".homeboy").exists());

        fs::write(remote.join("dirty-source.txt"), "dirty\n").expect("write dirty source file");
        let err = sync().expect_err("real dirty runner workspace is refused");
        assert!(err.message.contains("Homeboy Lab refused"));
        assert!(err.message.contains("dirty-source.txt"));
    });
}

#[test]
fn controller_routed_git_sync_materializes_bundle_for_public_remote() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        git(source.path(), &["init"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        git(source.path(), &["checkout", "-b", "fix/source-upgrade"]);
        fs::write(source.path().join("file.txt"), "source-upgrade\n").expect("write file");
        git(source.path(), &["add", "."]);
        git(source.path(), &["commit", "-m", "source upgrade"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Extra-Chill/homeboy.git",
            ],
        );

        crate::create(
            &format!(
                r#"{{"id":"lab-local-controller-git","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let (output, exit_code) = sync_workspace(
            "lab-local-controller-git",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: true,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Git);
        assert_eq!(output.current_workspace.local_path, output.local_path);
        assert_eq!(output.current_workspace.remote_path, output.remote_path);
        assert_eq!(
            output.current_workspace.sync_mode,
            RunnerWorkspaceSyncMode::Git
        );
        assert!(output.current_workspace.materialized);
        assert_eq!(
            output.current_workspace.source_commit,
            Some(output.snapshot_identity.clone())
        );
        assert_eq!(
            output.current_workspace.source_ref.as_deref(),
            Some("fix/source-upgrade")
        );
        assert_eq!(output.current_workspace.source_dirty, Some(false));
        let remote = Path::new(&output.remote_path);
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "--is-inside-work-tree"]),
            "true"
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "fix/source-upgrade"
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["config", "--get", "remote.origin.url"]),
            "https://github.com/Extra-Chill/homeboy.git"
        );
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).expect("read synced file"),
            "source-upgrade\n"
        );
    });
}

#[test]
fn controller_git_bundle_transfers_only_commits_missing_from_runner_cache() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        git(source.path(), &["init", "-b", "main"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Extra-Chill/homeboy.git",
            ],
        );
        let commit = |name: &str| {
            fs::write(source.path().join(name), format!("{name}\n")).expect("write file");
            git(source.path(), &["add", "."]);
            git(source.path(), &["commit", "-m", name]);
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"])
        };
        let first = commit("first.txt");

        crate::create(
            &format!(
                r#"{{"id":"lab-thin-bundle","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");
        let runner = crate::load("lab-thin-bundle").expect("load runner");
        let control = crate::workspace::WorkspaceControl::default();
        let materialize_with = |destination: &str, head: &str, git_fetch_refs: &[String]| {
            crate::workspace::git::materialize_git_bundle_controlled(
                &runner,
                crate::workspace::git::ControllerGitBundleMaterializationRequest {
                    metadata_only: false,
                    local_path: source.path(),
                    remote_path: destination,
                    head,
                    branch: Some("main"),
                    remote_url: "https://github.com/Extra-Chill/homeboy.git",
                    changed_since_base: None,
                    git_fetch_refs,
                    allow_dirty_lab_workspace: false,
                },
                &control,
            )
            .expect("materialize bundle")
        };
        let materialize = |destination: &str, head: &str| materialize_with(destination, head, &[]);
        let workspace = |name: &str| runner_root.path().join(name).display().to_string();

        // An empty runner cache receives the complete closure.
        let cold = materialize(&workspace("cold"), &first);
        assert!(cold.prerequisites.is_empty());

        let observations = homeboy_core::observation::ObservationStore::open_initialized_at(
            runner_root.path().join("timing.db"),
        )
        .unwrap();
        let run = observations
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing = homeboy_core::observation::phase_context::for_run(&observations, &run.id);

        // A later head carries only what the runner lacks.
        let second = commit("second.txt");
        let warm = materialize(&workspace("warm"), &second);
        assert_eq!(warm.prerequisites, vec![first.clone()]);
        let phases = observations.phase_spans(&run.id).unwrap();
        assert!(phases
            .span("stage.lab.source_materialization.delta_bundle_build")
            .is_some());
        assert!(phases
            .span("stage.lab.source_materialization.bundle_build")
            .is_none());
        let warm_workspace = workspace("warm");
        let warm_path = Path::new(&warm_workspace);
        assert_eq!(
            homeboy_test_support::git::output(warm_path, &["rev-parse", "HEAD"]),
            second
        );
        assert_eq!(
            fs::read_to_string(warm_path.join("first.txt")).unwrap(),
            "first.txt\n"
        );
        // The workspace owns its objects instead of borrowing the cache.
        assert!(!warm_path.join(".git/objects/info/alternates").exists());
        git(warm_path, &["fsck", "--connectivity-only"]);

        // Re-staging a head the cache already contains (a sibling of the same
        // batch, or its prepared bundle) transfers nothing: the workspace is
        // installed from the runner cache and owns its own objects.
        let again = materialize(&workspace("again"), &second);
        assert_eq!(again.provenance, "runner_object_cache");
        assert!(again.prerequisites.is_empty() && again.sha256.is_empty());
        let again_workspace = workspace("again");
        let again_path = Path::new(&again_workspace);
        assert_eq!(
            homeboy_test_support::git::output(again_path, &["rev-parse", "HEAD"]),
            second
        );
        assert_eq!(
            homeboy_test_support::git::output(again_path, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "main"
        );
        assert_eq!(
            homeboy_test_support::git::output(
                again_path,
                &["config", "--get", "remote.origin.url"]
            ),
            "https://github.com/Extra-Chill/homeboy.git"
        );
        assert!(!again_path.join(".git/objects/info/alternates").exists());
        git(again_path, &["fsck", "--connectivity-only"]);

        // A pinned commit that only the cache holds is copied into the
        // workspace, although the thin bundle carries no ref for it.
        git(source.path(), &["checkout", "-q", "-b", "side", &first]);
        let side = commit("side.txt");
        materialize(&workspace("side"), &side);
        git(source.path(), &["checkout", "-q", "main"]);
        let pinned = materialize_with(&workspace("pinned"), &second, std::slice::from_ref(&side));
        assert!(pinned.prerequisites.contains(&side));
        let pinned_workspace = workspace("pinned");
        let pinned_path = Path::new(&pinned_workspace);
        assert_eq!(
            homeboy_test_support::git::output(pinned_path, &["rev-parse", "HEAD"]),
            second
        );
        assert_eq!(
            homeboy_test_support::git::output(
                pinned_path,
                &["rev-parse", "--verify", &format!("{side}^{{commit}}")]
            ),
            side
        );
        assert!(!pinned_path.join(".git/objects/info/alternates").exists());
        assert_eq!(
            homeboy_test_support::git::output(
                pinned_path,
                &["for-each-ref", "refs/homeboy-retain/"]
            ),
            ""
        );

        // A cache that advertises a commit but lost its closure cannot install
        // a thin bundle; materialization falls back to the complete closure.
        let cache = std::path::PathBuf::from(crate::workspace::git::git_object_cache_path(
            &workspace("lost"),
            "https://github.com/Extra-Chill/homeboy.git",
        ));
        let third = commit("third.txt");
        let drop_cached_closure = || {
            fs::remove_dir_all(&cache).expect("drop runner cache");
            git(
                cache.parent().unwrap(),
                &["init", "-q", "--bare", cache.to_str().unwrap()],
            );
            let loose = |sha: &str| Path::new("objects").join(&sha[..2]).join(&sha[2..]);
            fs::create_dir_all(cache.join(loose(&second)).parent().unwrap()).unwrap();
            fs::copy(
                source.path().join(".git").join(loose(&second)),
                cache.join(loose(&second)),
            )
            .expect("keep only the advertised commit object");
            git(
                &cache,
                &["update-ref", &format!("refs/homeboy/{second}"), &second],
            );
        };
        drop_cached_closure();
        // The cache advertises `second` but cannot serve its closure: the
        // reuse fails closed and the commit is transferred instead.
        let unserved = materialize(&workspace("unserved"), &second);
        assert_eq!(unserved.provenance, "controller_git_bundle");
        assert_eq!(
            homeboy_test_support::git::output(
                Path::new(&workspace("unserved")),
                &["rev-parse", "HEAD"]
            ),
            second
        );
        // The complete transfer above repaired the cache. Drop its closure
        // again to exercise the thin-transfer fallback for the newer head.
        drop_cached_closure();
        let fallback = materialize(&workspace("lost"), &third);
        assert!(fallback.prerequisites.is_empty());
        let events = observations
            .control_plane_event_stream(
                &homeboy_control_plane_contract::RunId::new(run.id.as_str()).unwrap(),
            )
            .unwrap()
            .unwrap();
        let retry = events
            .iter()
            .find(|event| {
                event.kind == "materialization.retry"
                    && event.data["step"]
                        == "stage.lab.source_materialization.transfer_apply_verify"
            })
            .expect("the failed thin transfer must be visible in the run event stream");
        assert_eq!(retry.data["attempt"], 1);
        assert!(
            retry.data["message"].as_str().unwrap().contains("error"),
            "{}",
            retry.data
        );
        assert_eq!(
            homeboy_test_support::git::output(
                Path::new(&workspace("lost")),
                &["rev-parse", "HEAD"]
            ),
            third
        );
    });
}

#[test]
fn failed_cache_listing_is_retried_once_before_a_full_transfer() {
    use std::os::unix::fs::PermissionsExt;

    crate::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        git(source.path(), &["init", "-b", "main"]);
        let commit = |name: &str| {
            git(
                source.path(),
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "commit",
                    "--allow-empty",
                    "-m",
                    name,
                ],
            );
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"])
        };
        crate::create(
            &serde_json::json!({"id":"fixture", "kind":"local", "workspace_root":root.path()})
                .to_string(),
            false,
        )
        .unwrap();
        let runner = crate::load("fixture").unwrap();
        let materialize = |name: &str, head: &str| {
            crate::workspace::git::materialize_git_bundle_controlled(
                &runner,
                crate::workspace::git::ControllerGitBundleMaterializationRequest {
                    metadata_only: false,
                    local_path: source.path(),
                    remote_path: root.path().join(name).to_str().unwrap(),
                    head,
                    branch: Some("main"),
                    remote_url: "https://example.test/repo.git",
                    changed_since_base: None,
                    git_fetch_refs: &[],
                    allow_dirty_lab_workspace: false,
                },
                &crate::workspace::WorkspaceControl::default(),
            )
            .unwrap()
        };

        let fake_bin = home.path().join("fake-bin");
        fs::create_dir(&fake_bin).unwrap();
        let fake_git = fake_bin.join("git");
        fs::write(
            &fake_git,
            r#"#!/bin/sh
set -eu
if [ "${2:-}" = for-each-ref ] && [ "${4:-}" = --count=64 ]; then
    printf 'list\n' >> "$INVENTORY_TRACE"
    if [ "$(wc -l < "$INVENTORY_TRACE")" -le "$INVENTORY_FAILURES" ]; then
        echo 'fixture inventory listing failure' >&2
        exit 1
    fi
fi
PATH=$INVENTORY_REAL_PATH exec git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let trace = home.path().join("inventory-trace");
        std::env::set_var("INVENTORY_TRACE", &trace);
        std::env::set_var("INVENTORY_REAL_PATH", &path);
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(fake_bin).chain(std::env::split_paths(&path)))
                .unwrap(),
        );

        let observations = homeboy_core::observation::ObservationStore::open_initialized_at(
            root.path().join("timing.db"),
        )
        .unwrap();
        let run = observations
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing = homeboy_core::observation::phase_context::for_run(&observations, &run.id);

        std::env::set_var("INVENTORY_FAILURES", "0");
        let base = commit("base");
        assert!(materialize("cold", &base).prerequisites.is_empty());
        assert!(!trace.exists(), "a missing cache needs no Git listing");

        let head = commit("head");
        for (failures, name, expected) in [(1, "warm", vec![base]), (2, "full", Vec::new())] {
            // Advance HEAD before the second case because the first transfer warms the cache.
            let newer_head = (failures == 2).then(|| commit("newer"));
            fs::write(&trace, "").unwrap();
            std::env::set_var("INVENTORY_FAILURES", failures.to_string());
            let bundle = materialize(name, newer_head.as_deref().unwrap_or(&head));
            assert_eq!(bundle.provenance, "controller_git_bundle");
            assert_eq!(bundle.prerequisites, expected);
            assert_eq!(fs::read_to_string(&trace).unwrap(), "list\nlist\n");
        }
        let events = observations
            .control_plane_event_stream(
                &homeboy_control_plane_contract::RunId::new(run.id.as_str()).unwrap(),
            )
            .unwrap()
            .unwrap();
        let mut attempts: Vec<_> = events
            .iter()
            .filter(|event| {
                event.kind == "materialization.retry"
                    && event.data["step"] == "stage.lab.source_materialization.runner_inventory"
            })
            .map(|event| {
                assert!(event.data["message"]
                    .as_str()
                    .unwrap()
                    .contains("fixture inventory listing failure"));
                event.data["attempt"].as_u64().unwrap()
            })
            .collect();
        attempts.sort_unstable();
        assert_eq!(attempts, [1, 1, 2]);
    });
}

/// The bundle boundary is decided for the whole runner cache in a fixed number
/// of processes: excluded are exactly the cached commits known locally that do
/// not contain `HEAD`, in cache order, deduplicated.
#[test]
fn bundle_prerequisites_classify_every_cached_commit_at_once() {
    let source = tempfile::tempdir().unwrap();
    git(source.path(), &["init", "-q", "-b", "main"]);
    git(source.path(), &["config", "user.email", "t@example.com"]);
    git(source.path(), &["config", "user.name", "T"]);
    let commit = |name: &str| {
        fs::write(source.path().join(name), name).unwrap();
        git(source.path(), &["add", name]);
        git(source.path(), &["commit", "-q", "-m", name]);
        homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"])
    };
    let base = commit("base");
    let head = commit("head");
    let descendant = commit("descendant");
    git(source.path(), &["checkout", "-q", "-b", "side", &base]);
    let side = commit("side");
    git(source.path(), &["checkout", "-q", "main"]);
    let missing = "0123456789abcdef0123456789abcdef01234567".to_string();
    let cached = vec![
        side.clone(),
        missing,
        head.clone(),
        descendant,
        base.clone(),
        side.clone(),
    ];
    let control = crate::workspace::WorkspaceControl::default();
    let prerequisites =
        crate::workspace::git::bundle_prerequisites(source.path(), &head, &cached, &control)
            .unwrap();
    assert_eq!(prerequisites, vec![side, base]);
    assert!(
        crate::workspace::git::bundle_prerequisites(source.path(), &head, &[], &control)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn controller_routed_git_sync_rejects_shallow_source_checkout() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let clone_parent = tempfile::tempdir().expect("clone parent tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");

        git(origin.path(), &["init"]);
        git(origin.path(), &["config", "user.email", "test@example.com"]);
        git(origin.path(), &["config", "user.name", "Test User"]);
        fs::write(origin.path().join("file.txt"), "base\n").expect("write base file");
        git(origin.path(), &["add", "."]);
        git(origin.path(), &["commit", "-m", "base"]);
        fs::write(origin.path().join("file.txt"), "tip\n").expect("write tip file");
        git(origin.path(), &["commit", "-am", "tip"]);

        let source = clone_parent.path().join("source");
        let remote_url = format!("file://{}", origin.path().display());
        let clone_output = Command::new("git")
            .arg("clone")
            .arg("--depth")
            .arg("1")
            .arg(&remote_url)
            .arg(&source)
            .output()
            .expect("run shallow clone");
        assert!(
            clone_output.status.success(),
            "git clone failed: {}",
            String::from_utf8_lossy(&clone_output.stderr)
        );
        assert_eq!(
            homeboy_test_support::git::output(&source, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );

        crate::create(
            &format!(
                r#"{{"id":"lab-local-shallow-git","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let err = sync_workspace(
            "lab-local-shallow-git",
            RunnerWorkspaceSyncOptions {
                path: source.display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: true,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect_err("shallow source checkout should fail before bundle creation");

        assert!(err.message.contains("source checkout is shallow"));
        assert!(!err.message.contains("missing"));
        assert!(!err.message.contains("object"));
        let hint_text = err.details["tried"]
            .as_array()
            .expect("shallow checkout error includes recovery options")
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(hint_text.contains("fetch --unshallow"));
        assert!(hint_text.contains("--method source"));

        let refs = homeboy_test_support::git::output(&source, &["show-ref"]);
        fs::write(source.join("untracked.txt"), "preserve me\n").unwrap();
        homeboy_core::git::deepen_shallow_source(&source).expect("deepen source at admission");
        assert_eq!(
            homeboy_test_support::git::output(&source, &["show-ref"]),
            refs
        );
        assert_eq!(
            fs::read_to_string(source.join("untracked.txt")).unwrap(),
            "preserve me\n"
        );
        fs::remove_file(source.join("untracked.txt")).unwrap();
        let (output, status) = sync_workspace(
            "lab-local-shallow-git",
            RunnerWorkspaceSyncOptions {
                path: source.display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: true,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("deepened source bundles through runner sync");
        assert_eq!(status, 0);
        assert_eq!(
            homeboy_test_support::git::output(
                Path::new(&output.remote_path),
                &["rev-list", "--count", "HEAD"]
            ),
            "2"
        );
        let bundle = clone_parent.path().join("deepened.bundle");
        super::super::git::validate_controller_git_bundle_source(
            &source,
            &super::super::control::WorkspaceControl::default(),
        )
        .expect("deepened source passes shared bundle preflight");
        git(
            &source,
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
        );
        let restored = clone_parent.path().join("restored");
        git(
            clone_parent.path(),
            &[
                "clone",
                bundle.to_str().unwrap(),
                restored.to_str().unwrap(),
            ],
        );
        assert_eq!(
            homeboy_test_support::git::output(&restored, &["rev-list", "--count", "HEAD"]),
            "2"
        );
        assert_eq!(
            homeboy_test_support::git::output(&restored, &["rev-parse", "--is-shallow-repository"]),
            "false"
        );
    });
}

#[test]
fn git_sync_of_detached_extension_source_preserves_source_revision() {
    crate::test_support::with_isolated_home(|home| {
        let source = tempfile::tempdir().expect("source tempdir");
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let origin = home.path().join("origin.git");
        git(source.path(), &["init"]);
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        fs::create_dir_all(source.path().join("wordpress")).expect("extension dir");
        fs::write(
            source.path().join("wordpress/wordpress.json"),
            r#"{"name":"WordPress","version":"1.0.0"}"#,
        )
        .expect("write extension manifest");
        git(source.path(), &["add", "."]);
        git(source.path(), &["commit", "-m", "base"]);
        // Keep the origin local so this revision check never depends on network
        // access. The runner must still stage the unpublished detached commit.
        git(
            source.path(),
            &["clone", "--bare", ".", origin.to_str().unwrap()],
        );
        git(source.path(), &["checkout", "--detach", "HEAD"]);
        fs::write(
            source.path().join("wordpress/wordpress.json"),
            r#"{"name":"WordPress","version":"2.0.0"}"#,
        )
        .expect("write detached extension manifest");
        git(source.path(), &["add", "."]);
        git(
            source.path(),
            &["commit", "-m", "detached extension update"],
        );
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.display()),
            ],
        );
        let detached_head =
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);

        crate::create(
            &format!(
                r#"{{"id":"lab-local-detached-extension","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");

        let (output, exit_code) = sync_workspace(
            "lab-local-detached-extension",
            RunnerWorkspaceSyncOptions {
                path: source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: false,
                changed_since_base: None,
                git_fetch_refs: Vec::new(),
                snapshot_includes: Vec::new(),
                exact_snapshot: false,
                allow_dirty_lab_workspace: false,
                validation_dependency_ids: None,
                run_isolation_token: None,
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("sync workspace");

        assert_eq!(exit_code, 0);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Git);
        assert_eq!(output.snapshot_identity, detached_head);
        let remote = Path::new(&output.remote_path);
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "HEAD"]),
            detached_head
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "HEAD"
        );

        let install = homeboy_core::extension::lifecycle::install(
            &remote.join("wordpress").display().to_string(),
            Some("wordpress"),
        )
        .expect("install extension from synced detached workspace");

        assert_eq!(
            install.source_revision.as_deref(),
            Some(detached_head.as_str())
        );
        assert_eq!(
            homeboy_core::extension::lifecycle::read_source_revision("wordpress").as_deref(),
            Some(detached_head.as_str())
        );
    });
}

#[test]
fn git_materialization_fetches_changed_since_base_before_checkout() {
    let command = materialize_git_command(
        "/srv/homeboy/_lab_workspaces/homeboy-abc",
        "https://github.com/Extra-Chill/homeboy.git",
        "abc123",
        None,
        Some("def456"),
        &[],
        false,
    );

    assert!(command.contains("fetch --prune origin '+refs/heads/*:refs/remotes/origin/*'"));
    assert!(command.contains("rev-parse --verify -q 'def456^{commit}'"));
    assert!(command.contains("fetch origin def456"));
    assert!(command.contains("checkout --detach abc123"));
    assert!(command.contains("reset --hard"));
    assert!(command.contains("reset --hard abc123"));
}

#[test]
fn git_bundle_materialization_disables_lazy_fetches() {
    let command = git_bundle_install_command(
        "/srv/homeboy/_lab_workspaces/homeboy-abc",
        "abc123",
        None,
        "https://github.example.invalid/example-org/private-source.git",
        Some("def456"),
        false,
        BundleTransfer {
            metadata_only: false,
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            object_cache: "/srv/homeboy/_lab_workspaces/.homeboy-git-cache/0123456789abcdef.git",
            prerequisites: &[],
            retain: &[],
        },
    );

    assert!(command.contains("export GIT_NO_LAZY_FETCH=1"));
    assert!(command.contains("shasum -a 256"));
    assert!(command.contains("trap 'rm -rf"));
    assert!(command.contains("rev-parse --verify -q def456^{commit}"));
    assert!(command.contains("merge-base def456 HEAD"));
}

#[test]
fn git_bundle_materialization_rejects_digest_mismatch_before_clone() {
    let root = tempfile::tempdir().expect("runner root");
    let command = git_bundle_install_command(
        &root.path().join("workspace").display().to_string(),
        "abc123",
        None,
        "https://github.example.invalid/example-org/private-source.git",
        None,
        false,
        BundleTransfer {
            metadata_only: false,
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            object_cache: "/srv/homeboy/_lab_workspaces/.homeboy-git-cache/0123456789abcdef.git",
            prerequisites: &[],
            retain: &[],
        },
    );
    let mut child = Command::new("sh")
        .args(["-c", &command])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start bundle materialization");
    child
        .stdin
        .take()
        .expect("bundle stdin")
        .write_all(b"not a bundle")
        .expect("write malformed bundle");

    let output = child.wait_with_output().expect("wait for materialization");
    assert!(
        !output.status.success(),
        "a digest mismatch must fail before Git can clone the transfer"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("bundle file"),
        "Git must never read a transfer whose digest did not verify: {stderr}"
    );
    assert!(!root.path().join("workspace.bundle").exists());
}

#[test]
fn git_materialization_restores_workspace_owner_after_root_run() {
    let command = materialize_git_command(
        "/var/lib/sampleplugin/workspace/_lab_workspaces/homeboy-abc",
        "https://github.com/Extra-Chill/homeboy.git",
        "abc123",
        None,
        None,
        &[],
        false,
    );

    assert!(command.contains("owner_path=$parent"));
    assert!(command.contains("stat -c '%u:%g'"));
    assert!(command.contains("stat -f '%u:%g'"));
    assert!(command.contains("[ \"$(id -u)\" = \"0\" ]"));
    assert!(command.contains("[ \"$owner\" != \"0:0\" ]"));
    assert!(command.contains("chown \"$owner\" $parent"));
    assert!(command.contains("chown -R \"$owner\" $dest"));
}

#[test]
fn git_materialization_fetches_extra_refs_before_changed_since_sha() {
    let command = materialize_git_command(
        "/srv/homeboy/_lab_workspaces/homeboy-abc",
        "https://github.com/Extra-Chill/homeboy.git",
        "abc123",
        None,
        Some("def456"),
        &["refs/heads/main".to_string()],
        false,
    );

    let extra_ref_index = command
        .find("fetch origin refs/heads/main")
        .expect("fetches advertised ref");
    let changed_since_index = command
        .find("rev-parse --verify -q 'def456^{commit}'")
        .expect("verifies changed-since commit");

    assert!(extra_ref_index < changed_since_index);
}

#[test]
fn git_bundle_materialization_failure_before_install_leaves_destination_absent() {
    // Every step before the atomic install must gate it. The dirty guard sits
    // inside the `&&` chain, so its own `;` must not let a step that fails
    // after the clone fall through to `mv "$tmp" "$dest"`.
    let source = tempfile::tempdir().expect("source");
    let root = tempfile::tempdir().expect("runner root");
    git(source.path(), &["init", "-q", "-b", "main"]);
    git(source.path(), &["config", "user.email", "test@example.com"]);
    git(source.path(), &["config", "user.name", "Test User"]);
    fs::write(source.path().join("file.txt"), "file\n").unwrap();
    git(source.path(), &["add", "."]);
    git(source.path(), &["commit", "-q", "-m", "file"]);
    let bundle = root.path().join("source.bundle");
    git(
        source.path(),
        &["bundle", "create", bundle.to_str().unwrap(), "HEAD"],
    );
    let bytes = fs::read(&bundle).unwrap();
    let destination = root.path().join("workspace");
    for allow_dirty in [false, true] {
        let command = git_bundle_install_command(
            &destination.display().to_string(),
            // Absent from the bundle: the clone succeeds, the checkout fails.
            "0000000000000000000000000000000000000001",
            Some("main"),
            "https://github.example.invalid/example-org/private-source.git",
            None,
            allow_dirty,
            BundleTransfer {
                metadata_only: false,
                sha256: &homeboy_engine_primitives::content_hash::sha256_hex(&bytes),
                object_cache: &root.path().join("cache.git").display().to_string(),
                prerequisites: &[],
                retain: &[],
            },
        );
        let mut child = Command::new("sh")
            .args(["-c", &command])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start bundle materialization");
        child
            .stdin
            .take()
            .expect("bundle stdin")
            .write_all(&bytes)
            .expect("write bundle");
        assert!(!child.wait().expect("wait").success());
        assert!(
            !destination.exists(),
            "a failed checkout must never install the workspace (allow_dirty={allow_dirty})"
        );
    }
}

#[test]
fn git_bundle_install_into_relative_destination_records_object_cache() {
    // The batch protocol installs into `./git` (#20431). The cache record
    // runs `git -C "$cache" fetch "$bundle"`, so a relative bundle path
    // silently failed and every later transfer shipped the full closure.
    let source = tempfile::tempdir().expect("source");
    let root = tempfile::tempdir().expect("runner root");
    git(source.path(), &["init", "-q", "-b", "main"]);
    git(source.path(), &["config", "user.email", "test@example.com"]);
    git(source.path(), &["config", "user.name", "Test User"]);
    fs::write(source.path().join("file.txt"), "file\n").unwrap();
    git(source.path(), &["add", "."]);
    git(source.path(), &["commit", "-q", "-m", "file"]);
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(source.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let bundle = root.path().join("source.bundle");
    git(
        source.path(),
        &["bundle", "create", bundle.to_str().unwrap(), "HEAD"],
    );
    let bytes = fs::read(&bundle).unwrap();
    let cache = root.path().join("cache.git");
    let command = git_bundle_install_command(
        "./git",
        &head,
        None,
        "https://github.example.invalid/example-org/source.git",
        None,
        false,
        BundleTransfer {
            metadata_only: true,
            sha256: &homeboy_engine_primitives::content_hash::sha256_hex(&bytes),
            object_cache: &cache.display().to_string(),
            prerequisites: &[],
            retain: &[],
        },
    );
    let mut child = Command::new("sh")
        .args(["-c", &command])
        .current_dir(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start bundle materialization");
    child
        .stdin
        .take()
        .expect("bundle stdin")
        .write_all(&bytes)
        .expect("write bundle");
    assert!(child.wait().expect("wait").success());
    let recorded = Command::new("git")
        .args(["-C", cache.to_str().unwrap(), "rev-parse", "--verify", "-q"])
        .arg(format!("refs/homeboy/{head}"))
        .output()
        .unwrap();
    assert!(
        recorded.status.success(),
        "the object cache must record the transferred head"
    );
}

#[test]
fn git_materialization_dirty_guard_refuses_by_default_and_warns_on_override() {
    for allow_dirty in [false, true] {
        let command = materialize_git_command(
            "/srv/homeboy/_lab_workspaces/homeboy-abc",
            "https://github.com/Extra-Chill/homeboy.git",
            "abc123",
            None,
            None,
            &[],
            allow_dirty,
        );

        assert_eq!(
            command.contains("Homeboy Lab refused to overwrite a dirty runner workspace"),
            !allow_dirty
        );
        assert_eq!(command.contains("exit 97"), !allow_dirty);
        assert_eq!(
            command.contains("Pass --allow-dirty-lab-workspace"),
            !allow_dirty
        );
        assert_eq!(
            command.contains("Homeboy Lab warning: --allow-dirty-lab-workspace"),
            allow_dirty
        );
        assert!(command.contains("git -C \"$dest\" reset --hard"));
    }
}

#[test]
fn dirty_git_sync_without_changed_since_reports_supported_remediation() {
    let source = super::dirty_git_repo();

    let err = match git_snapshot(source.path(), None, Vec::new(), false) {
        Ok(_) => panic!("dirty git sync should fail"),
        Err(err) => err,
    };

    assert!(err.message.contains("requires a clean working tree"));
    assert!(!err.message.contains("use --mode snapshot"));
    let hint_text = err.details["tried"]
        .as_array()
        .expect("dirty git sync error includes recovery options")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(hint_text.contains("Commit or stash"));
    assert!(hint_text.contains("--placement local"));
    assert!(hint_text.contains("homeboy runner workspace sync <runner-id>"));
}

#[test]
fn dirty_changed_since_git_sync_explains_snapshot_is_unavailable() {
    let source = super::dirty_git_repo();

    let err = match git_snapshot(source.path(), Some("abc123"), Vec::new(), false) {
        Ok(_) => panic!("dirty changed-since git sync should fail"),
        Err(err) => err,
    };

    assert!(err.message.contains("requires a clean working tree"));
    assert!(err
        .message
        .contains("snapshot sync cannot honor --changed-since"));
    assert!(err.message.contains("because it excludes .git metadata"));
    assert!(!err.message.contains("use --mode snapshot"));
    let hint_text = err.details["tried"]
        .as_array()
        .expect("changed-since error includes recovery options")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(hint_text.contains("--placement local"));
    assert!(hint_text.contains("Omit --changed-since"));
}

fn pack_count(repo: &Path) -> usize {
    fs::read_dir(repo.join(".git/objects/pack"))
        .expect("pack dir")
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .count()
}

#[test]
fn promisor_bundle_hydration_fetches_missing_blobs_in_one_batch() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(
            origin.path(),
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        const FILES: usize = 40;
        for index in 0..FILES {
            fs::write(
                author.path().join(format!("file-{index}.txt")),
                format!("content {index}\n"),
            )
            .expect("write file");
        }
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "many blobs"]);
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        git(author.path(), &["push", "origin", "main"]);
        git(
            source.path(),
            &[
                "clone",
                "--no-checkout",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        // Keep Git's own auto-maintenance out of the pack count.
        git(source.path(), &["config", "gc.auto", "0"]);
        git(source.path(), &["config", "maintenance.auto", "false"]);
        assert!(
            ref_has_missing_objects(source.path(), "HEAD").expect("probe"),
            "the fixture must start with promised blobs missing"
        );
        let packs_before = pack_count(source.path());

        hydrate_controller_bundle_objects(source.path(), &["HEAD".to_string()])
            .expect("hydrate promisor closure");

        assert!(
            !ref_has_missing_objects(source.path(), "HEAD").expect("probe"),
            "every promised object must be present after hydration"
        );
        let added = pack_count(source.path()) - packs_before;
        assert!(
            added <= 1,
            "hydrating {FILES} missing blobs must fetch them in one batch, not one pack per blob (added {added} packs)"
        );

        // A complete closure needs no further transfer. A refetch of objects
        // already present can leave no new pack, so watch the remote itself.
        let contacted = source.path().join(".git/remote-contacted");
        git(
            source.path(),
            &[
                "config",
                "remote.origin.uploadpack",
                &format!("touch '{}'; git-upload-pack", contacted.display()),
            ],
        );
        hydrate_controller_bundle_objects(source.path(), &["HEAD".to_string()])
            .expect("hydrate complete closure");
        assert!(
            !contacted.exists(),
            "a complete closure must not contact its remote"
        );
    });
}

/// #20279: a bundle with runner-cached prerequisites is a thin pack, so
/// `pack-objects --thin` reads the prerequisite's old blobs at every changed
/// path as delta bases. In a blob:none controller checkout those blobs are
/// promised, and with lazy fetching disabled `git bundle create` died.
#[test]
fn promisor_bundle_with_prerequisites_hydrates_thin_pack_delta_bases() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(
            origin.path(),
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        for revision in 0..2 {
            let body: String = (0..4000)
                .map(|line| format!("{revision}-{line}\n"))
                .collect();
            fs::write(author.path().join("tracked.txt"), body).expect("write file");
            git(author.path(), &["add", "."]);
            git(
                author.path(),
                &["commit", "-m", &format!("revision {revision}")],
            );
        }
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        git(author.path(), &["push", "origin", "main"]);
        git(
            source.path(),
            &[
                "clone",
                "--no-checkout",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        let prerequisite =
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD~1"]);
        let base_blob = homeboy_test_support::git::output(
            source.path(),
            &["rev-parse", &format!("{prerequisite}:tracked.txt")],
        );
        let head_blob =
            homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD:tracked.txt"]);
        // Hydrate exactly the objects the bundle sends, as a delta transfer
        // from the runner's cached commit would need.
        git(
            source.path(),
            &[
                "-c",
                "fetch.negotiationAlgorithm=noop",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--filter=blob:none",
                "origin",
                &head_blob,
            ],
        );
        assert!(
            git_without_lazy_fetch(source.path(), &["cat-file", "-e", &base_blob]).is_err(),
            "the fixture must start with the prerequisite's blob promised"
        );

        // The outgoing range is complete. History the runner already caches is
        // not missing from it, and must not trigger a full refetch.
        let control = crate::workspace::WorkspaceControl::default();
        hydrate_controller_bundle_range(
            source.path(),
            &["HEAD".to_string()],
            std::slice::from_ref(&prerequisite),
            &control,
        )
        .expect("hydrate outgoing range");
        assert!(
            git_without_lazy_fetch(source.path(), &["cat-file", "-e", &base_blob]).is_err(),
            "hydrating a delta must not refetch history behind its prerequisite"
        );

        let bundle = source.path().join(".git/thin.bundle");
        let output = crate::workspace::git::create_controller_bundle(
            source.path(),
            &bundle,
            &["HEAD".to_string()],
            &[prerequisite],
            "build batch Git bundle",
            &control,
        )
        .expect("bundle child runs");
        assert!(
            output.status.success(),
            "thin bundle over a partial clone must succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git_without_lazy_fetch(source.path(), &["cat-file", "-e", &base_blob])
            .expect("the delta base was hydrated");
    });
}

/// #18121: a promisor remote that refuses bare object-id wants (protocol v0
/// without `allowAnySHA1InWant`) made the batched fetch fail, so the gate was
/// abandoned with promisor objects unavailable. Hydration now repairs the
/// closure with one unfiltered refetch of the requested refs before failing.
#[test]
fn promisor_bundle_hydration_repairs_a_refused_batched_fetch_with_an_unfiltered_refetch() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        for index in 0..3 {
            fs::write(
                author.path().join(format!("file-{index}.txt")),
                format!("content {index}\n"),
            )
            .expect("write file");
        }
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "blobs"]);
        git(
            author.path(),
            &[
                "push",
                &format!("file://{}", origin.path().display()),
                "main",
            ],
        );
        git(
            source.path(),
            &[
                "clone",
                "--no-checkout",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        // Protocol v0 refuses wants for unadvertised objects, so the batched
        // object-id fetch fails exactly like a remote that cannot serve it.
        git(source.path(), &["config", "protocol.version", "0"]);
        git(source.path(), &["config", "gc.auto", "0"]);
        git(source.path(), &["config", "maintenance.auto", "false"]);
        assert!(
            ref_has_missing_objects(source.path(), "HEAD").expect("probe"),
            "the fixture must start with promised blobs missing"
        );

        hydrate_controller_bundle_objects(source.path(), &["HEAD".to_string()])
            .expect("the unfiltered repair completes the refused closure");

        assert!(
            !ref_has_missing_objects(source.path(), "HEAD").expect("probe"),
            "every promised object must be present after the repair"
        );
    });
}

/// #18121: a closure the controller cannot hydrate names the failing
/// operation and the controller checkout path, not only a repair command.
#[test]
fn unrepairable_promisor_closure_names_the_operation_and_checkout_path() {
    crate::test_support::with_isolated_home(|_| {
        let origin = tempfile::tempdir().expect("origin tempdir");
        let author = tempfile::tempdir().expect("author tempdir");
        let source = tempfile::tempdir().expect("source tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        fs::write(author.path().join("file.txt"), "content\n").expect("write file");
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "blob"]);
        git(
            author.path(),
            &[
                "push",
                &format!("file://{}", origin.path().display()),
                "main",
            ],
        );
        git(
            source.path(),
            &[
                "clone",
                "--no-checkout",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        git(source.path(), &["config", "gc.auto", "0"]);
        git(source.path(), &["config", "maintenance.auto", "false"]);
        // The promisor remote disappears: neither the batched fetch nor the
        // unfiltered repair can reach it.
        fs::remove_dir_all(origin.path()).expect("remove origin");

        let error = hydrate_controller_bundle_objects(source.path(), &["HEAD".to_string()])
            .expect_err("an unreachable promisor remote cannot complete the closure");

        assert_eq!(
            error.details["reason"],
            "controller_git_object_closure_unavailable"
        );
        let checkout = source.path().display().to_string();
        assert_eq!(error.details["local_path"], checkout);
        assert!(
            error
                .message
                .contains(&format!("in controller checkout `{checkout}`")),
            "{}",
            error.message
        );
        assert!(
            error
                .message
                .starts_with("refetch controller git bundle commits failed"),
            "{}",
            error.message
        );
    });
}

#[cfg(unix)]
struct PromisorTransportFixture {
    origin: tempfile::TempDir,
    source: tempfile::TempDir,
    transport: tempfile::TempDir,
    base: String,
    base_blob: String,
    head: String,
    unrelated_blob: String,
}

#[cfg(unix)]
impl PromisorTransportFixture {
    fn new() -> Self {
        let origin = tempfile::tempdir().unwrap();
        let author = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let transport = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);
        git(
            origin.path(),
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        git(author.path(), &["init", "-b", "main"]);
        git(author.path(), &["config", "user.email", "test@example.com"]);
        git(author.path(), &["config", "user.name", "Test User"]);
        fs::write(author.path().join("removed.txt"), "historical base\n").unwrap();
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "base"]);
        let base = homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD"]);
        let base_blob =
            homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD:removed.txt"]);
        fs::remove_file(author.path().join("removed.txt")).unwrap();
        fs::write(author.path().join("file.txt"), "published head\n").unwrap();
        git(author.path(), &["add", "-A"]);
        git(author.path(), &["commit", "-m", "published head"]);
        git(
            author.path(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", origin.path().display()),
            ],
        );
        git(author.path(), &["push", "origin", "main"]);
        git(author.path(), &["checkout", "-b", "unrelated"]);
        fs::write(author.path().join("unrelated.txt"), "unrelated secret\n").unwrap();
        git(author.path(), &["add", "."]);
        git(author.path(), &["commit", "-m", "unrelated"]);
        let unrelated_blob =
            homeboy_test_support::git::output(author.path(), &["rev-parse", "HEAD:unrelated.txt"]);
        git(author.path(), &["push", "origin", "unrelated"]);
        git(
            source.path(),
            &[
                "clone",
                "--filter=blob:none",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );
        git(source.path(), &["config", "user.email", "test@example.com"]);
        git(source.path(), &["config", "user.name", "Test User"]);
        fs::write(source.path().join("file.txt"), "local unpushed head\n").unwrap();
        git(source.path(), &["commit", "-am", "local unpushed head"]);
        let head = homeboy_test_support::git::output(source.path(), &["rev-parse", "HEAD"]);
        assert!(git_without_lazy_fetch(origin.path(), &["cat-file", "-e", &head]).is_err());
        git(source.path(), &["remote", "rename", "origin", "controller"]);
        git(
            source.path(),
            &[
                "remote",
                "set-url",
                "controller",
                "ssh://git@promisor.example.test/repo.git",
            ],
        );
        git(
            source.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://127.0.0.1:1/unreachable.git",
            ],
        );
        git(source.path(), &["config", "gc.auto", "0"]);
        git(source.path(), &["config", "maintenance.auto", "false"]);
        let fixture = Self {
            origin,
            source,
            transport,
            base,
            base_blob,
            head,
            unrelated_blob,
        };
        fixture.assert_missing();
        fixture
    }

    fn assert_missing(&self) {
        for blob in [&self.base_blob, &self.unrelated_blob] {
            assert!(
                git_without_lazy_fetch(self.source.path(), &["cat-file", "-e", blob]).is_err(),
                "filtered clone must really omit {blob}"
            );
        }
    }

    fn configure(&self, hang_on_call: usize) {
        use homeboy_core::component::GithubHostConfig;
        use homeboy_core::defaults::{save_config, HomeboyConfig};
        use homeboy_core::error::posix_quote_arg;
        use std::collections::HashMap;

        let script = self.transport.path().join("ssh");
        let log = self.transport.path().join("calls");
        let body = format!(
            "if [ {hang_on_call} -gt 0 ] && [ \"$(wc -l < {})\" -ge {hang_on_call} ]; then\ntrap '' TERM\nsleep 30 &\necho $! > {}\nwait\nelse\nexec git-upload-pack {}\nfi\n",
            posix_quote_arg(&log.display().to_string()),
            posix_quote_arg(&self.transport.path().join("descendant.pid").display().to_string()),
            posix_quote_arg(&self.origin.path().display().to_string()),
        );
        homeboy_test_support::write_executable(&script, format!(
            "#!/bin/sh\n[ \"$HOMEBOY_PROMISOR_CONTROLLER\" = required ] || exit 91\n[ \"$HTTPS_PROXY\" = http://controller-proxy.example.test:8123 ] || exit 92\n[ \"$PWD\" = {} ] || exit 93\ncase \"$*\" in *promisor.example.test*) ;; *) exit 94 ;; esac\nprintf '%s\\n' \"$PWD $*\" >> {}\n{}",
            posix_quote_arg(&self.source.path().display().to_string()), posix_quote_arg(&log.display().to_string()), body
        ), 0o755).unwrap();

        save_config(&HomeboyConfig {
            github_hosts: HashMap::from([
                (
                    "promisor.example.test".to_string(),
                    GithubHostConfig {
                        proxy: Some("http://controller-proxy.example.test:8123".to_string()),
                        env: HashMap::from([
                            (
                                "GIT_SSH_COMMAND".to_string(),
                                posix_quote_arg(&script.display().to_string()),
                            ),
                            ("GIT_SSH_VARIANT".to_string(), "ssh".to_string()),
                            (
                                "HOMEBOY_PROMISOR_CONTROLLER".to_string(),
                                "required".to_string(),
                            ),
                        ]),
                    },
                ),
                (
                    "127.0.0.1".to_string(),
                    GithubHostConfig {
                        proxy: Some("http://wrong-origin-proxy.example.test:8123".to_string()),
                        env: HashMap::from([(
                            "HOMEBOY_PROMISOR_CONTROLLER".to_string(),
                            "wrong-host".to_string(),
                        )]),
                    },
                ),
            ]),
            ..HomeboyConfig::default()
        })
        .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn promisor_configured_transport_seals_local_lab_bundle_without_runner_transport() {
    crate::test_support::with_isolated_home(|_| {
        let fixture = PromisorTransportFixture::new();
        // Fail deterministically without persisted policy, rather than depending
        // on DNS or ambient SSH configuration to reject the fixture hostname.
        git(
            fixture.source.path(),
            &["config", "core.sshCommand", "false"],
        );
        let config_before = fs::read(fixture.source.path().join(".git/config")).unwrap();
        let error = hydrate_controller_bundle_objects(
            fixture.source.path(),
            &[fixture.head.clone(), fixture.base.clone()],
        )
        .expect_err("missing host policy must fail");
        assert_eq!(
            error.details["reason"],
            "controller_git_object_closure_unavailable"
        );
        fixture.assert_missing();
        fixture.configure(0);
        let runner_root = tempfile::tempdir().unwrap();
        crate::create(
            &format!(
                r#"{{"id":"lab-promisor-transport","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .unwrap();
        let timing_root = tempfile::tempdir().unwrap();
        let timing_store = homeboy_core::observation::ObservationStore::open_initialized_at(
            timing_root.path().join("timing.db"),
        )
        .unwrap();
        let timing_run = timing_store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing =
            homeboy_core::observation::phase_context::for_run(&timing_store, &timing_run.id);
        let (output, status) = sync_workspace(
            "lab-promisor-transport",
            RunnerWorkspaceSyncOptions {
                path: fixture.source.path().display().to_string(),
                mode: RunnerWorkspaceSyncMode::Git,
                controller_routed_git: true,
                changed_since_base: Some(fixture.base.clone()),
                ..Default::default()
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("persisted selected-promisor policy must hydrate and seal the bundle");
        let reopened = homeboy_core::observation::ObservationStore::open_initialized_at(
            timing_store.database_path(),
        )
        .unwrap();
        let spans = reopened.phase_spans(&timing_run.id).unwrap().spans;
        for name in [
            "runner_inventory",
            "bundle_object_closure",
            "delta_computation",
            "bundle_build",
            "bundle_hash",
            "transfer_apply_verify",
        ] {
            let id = format!("stage.lab.source_materialization.{name}");
            let span = spans
                .iter()
                .find(|span| span.id == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(span.duration_ms.is_some());
            assert_eq!(
                span.status,
                homeboy_engine_primitives::phase_timing::PhaseStatus::Ok
            );
        }
        assert_eq!(status, 0);
        assert_eq!(output.sync_mode, RunnerWorkspaceSyncMode::Git);
        assert!(output.materialization_plan.controller_git_bundle.is_some());
        assert_eq!(output.snapshot_identity, fixture.head);
        let remote = Path::new(&output.remote_path);
        assert_eq!(
            homeboy_test_support::git::output(remote, &["rev-parse", "HEAD"]),
            fixture.head
        );
        assert_eq!(
            homeboy_test_support::git::output(remote, &["merge-base", &fixture.base, "HEAD"]),
            fixture.base
        );
        assert_eq!(
            homeboy_test_support::git::output(
                remote,
                &["show", &format!("{}:removed.txt", fixture.base)]
            ),
            "historical base"
        );
        assert_eq!(
            fs::read_to_string(remote.join("file.txt")).unwrap(),
            "local unpushed head\n"
        );
        assert!(git_without_lazy_fetch(remote, &["cat-file", "-e", &fixture.base_blob]).is_ok());
        assert!(git_without_lazy_fetch(
            fixture.source.path(),
            &["cat-file", "-e", &fixture.unrelated_blob]
        )
        .is_err());
        assert_eq!(
            fs::read(fixture.source.path().join(".git/config")).unwrap(),
            config_before
        );
        let runner_config = fs::read_to_string(remote.join(".git/config")).unwrap();
        for forbidden in [
            "promisor",
            "sshCommand",
            "controller-proxy",
            "wrong-origin-proxy",
            "credential",
            "HOMEBOY_PROMISOR_CONTROLLER",
        ] {
            assert!(
                !runner_config.contains(forbidden),
                "runner config leaked {forbidden}"
            );
        }
        let calls = fs::read_to_string(fixture.transport.path().join("calls")).unwrap();
        assert!(
            calls.lines().count() >= 2,
            "both ref repair and batched blob fetch must use configured transport"
        );
        assert!(calls
            .lines()
            .all(|line| line.starts_with(&fixture.source.path().display().to_string())));
        assert_ne!(
            std::env::var("HOMEBOY_PROMISOR_CONTROLLER").ok().as_deref(),
            Some("required")
        );
    });
}

#[cfg(unix)]
fn assert_hung_promisor_transport_stopped(cancel: bool, batched: bool) {
    use crate::workspace::WorkspaceControl;
    use homeboy_core::cooperative_control::CooperativeControl;
    use homeboy_engine_primitives::command::process_is_running;
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    crate::test_support::with_isolated_home(|_| {
        let fixture = PromisorTransportFixture::new();
        fixture.configure(if batched { 2 } else { 1 });
        let pid_file = fixture.transport.path().join("descendant.pid");
        let observed_pid = pid_file.clone();
        let control = WorkspaceControl::new(CooperativeControl::new(
            Instant::now() + Duration::from_secs(60), // setup watchdog only
            Arc::new(move || cancel && observed_pid.exists()),
        ));
        let transport_pid = pid_file.clone();
        let deadline = OnceLock::new();
        let control = control.with_checkpoint_observer(Arc::new(move || {
            // Arm a real deadline only once the target transport has spawned
            // its descendant. Git fixture/setup time is not the behavior under
            // test, and can exceed a fixed two-second budget under suite load.
            if !cancel && transport_pid.exists() {
                let deadline = *deadline.get_or_init(|| Instant::now() + Duration::from_millis(50));
                WorkspaceControl::before(Some(deadline)).checkpoint()?;
            }
            Ok(())
        }));
        let runner_root = tempfile::tempdir().unwrap();
        crate::create(
            &format!(
                r#"{{"id":"lab-hung-promisor","kind":"local","workspace_root":"{}"}}"#,
                runner_root.path().display()
            ),
            false,
        )
        .unwrap();
        let runner = crate::load("lab-hung-promisor").unwrap();
        let destination = runner_root.path().join("workspace");
        let destination_text = destination.display().to_string();
        let result = crate::workspace::git::materialize_git_bundle_controlled(
            &runner,
            crate::workspace::git::ControllerGitBundleMaterializationRequest {
                metadata_only: false,
                local_path: fixture.source.path(),
                remote_path: &destination_text,
                head: &fixture.head,
                branch: Some("main"),
                remote_url: "https://127.0.0.1:1/unreachable.git",
                changed_since_base: Some(&fixture.base),
                git_fetch_refs: &[],
                allow_dirty_lab_workspace: false,
            },
            &control,
        );
        let error = result.err().expect("hung transport must be interrupted");
        assert_eq!(error.details["workspace_sync"]["command_started"], true);
        assert_eq!(
            error.details["workspace_sync"]["action"],
            if batched {
                "fetch promisor objects"
            } else {
                "refetch controller git bundle commits"
            }
        );
        if cancel {
            assert_eq!(error.details["workspace_sync"]["cancelled"], true);
        } else {
            assert!(
                error.message.contains("timed out") || error.message.contains("deadline"),
                "{}",
                error.message
            );
        }
        let pid = fs::read_to_string(pid_file)
            .expect("hung SSH must have started its descendant")
            .trim()
            .parse::<u32>()
            .unwrap();
        assert!(
            !process_is_running(pid),
            "transport descendant {pid} survived invocation-owned cleanup"
        );
        assert!(
            !destination.exists(),
            "interrupted hydration must not install an unsealed workspace"
        );
        fixture.assert_missing();
    });
}

#[cfg(unix)]
#[test]
fn promisor_configured_transport_deadline_or_cancellation_reaps_hung_descendant() {
    for (cancel, batched) in [(false, false), (true, false), (false, true), (true, true)] {
        assert_hung_promisor_transport_stopped(cancel, batched);
    }
}
