//! Every test drives the public `cleanup` entry point in an isolated home.

use super::*;
use crate::controller_scratch::{
    abandon_attempt_for_test, allocate_attempt_at, cleanup, index_path, release_attempt,
    with_index_lock, write_index_at_unlocked, ControllerScratchCleanupOutput,
};
use homeboy_core::observation::disk_budget::test_seam::{
    override_disk_capacity_for_test, DiskCapacityFixtureGuard,
};
use homeboy_core::observation::disk_budget::FilesystemCapacity;
use homeboy_core::observation::{NewRunRecordBuilder, RunStatus};
use homeboy_core::test_support::HomeGuard;
use homeboy_test_support::git::run as run_git;

struct Fixture {
    _home: HomeGuard,
    _capacity: DiskCapacityFixtureGuard,
    data: PathBuf,
}

fn fixture_with(capacity: FilesystemCapacity) -> Fixture {
    let home = HomeGuard::new();
    let data = homeboy_core::paths::homeboy_data().expect("data root");
    fs::create_dir_all(&data).expect("create data root");
    Fixture {
        _capacity: override_disk_capacity_for_test(&data, capacity),
        _home: home,
        data,
    }
}

fn fixture() -> Fixture {
    fixture_with(FilesystemCapacity::AMPLE_FOR_TEST)
}

/// Plenty of bytes, fewer inodes than the default reserve.
fn low_inodes() -> FilesystemCapacity {
    FilesystemCapacity {
        available_inodes: 10,
        ..FilesystemCapacity::AMPLE_FOR_TEST
    }
}

impl Fixture {
    /// A lease released two days ago by an exited owner. Its checkout declares
    /// `deps` and `packages/app/deps`, ignores both, and has an uncommitted
    /// edit and an untracked file.
    fn finished_attempt(&self, run_id: &str) -> PathBuf {
        let allocation =
            allocate_attempt_at(&self.data, run_id, "plan", "task", 1).expect("allocate");
        let workspace = allocation.path.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        run_git(&workspace, &["init", "-b", "main"]);
        write(&workspace, "source.txt", "base\n");
        write(&workspace, ".gitignore", "deps\n");
        write(
            &workspace,
            "homeboy.json",
            r#"{"artifact_cleanup_paths":["deps","packages/app/deps"]}"#,
        );
        commit(&workspace);
        write(&workspace, "source.txt", "candidate\n");
        write(&workspace, "notes.txt", "untracked\n");
        write(&workspace, "deps/library/index.js", "dependency\n");
        write(&workspace, "packages/app/deps/index.js", "dependency\n");
        release_attempt(&allocation, "test", serde_json::Value::Null).expect("release");
        abandon_attempt_for_test(&allocation).expect("exited owner");
        let index_path = index_path().expect("index path");
        with_index_lock(&index_path, || {
            let mut index = read_index_at_unlocked(&index_path)?;
            for resource in &mut index.resources {
                if resource.run_id == run_id {
                    resource.finalized_at =
                        Some((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339());
                }
            }
            write_index_at_unlocked(&index_path, &index)
        })
        .expect("age lease");
        workspace
    }
}

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("directories");
    fs::write(path, content).expect("write");
}

fn commit(workspace: &Path) {
    run_git(workspace, &["add", "."]);
    run_git(
        workspace,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@example.test",
            "commit",
            "-m",
            "state",
        ],
    );
}

fn run_cleanup(apply: bool) -> ControllerScratchCleanupOutput {
    run_cleanup_until(apply, None)
}

fn run_cleanup_until(apply: bool, deadline: Option<Instant>) -> ControllerScratchCleanupOutput {
    cleanup(
        ControllerScratchCleanupOptions {
            apply,
            limit: 20,
            full: false,
            retention_override_seconds: None,
        },
        None,
        deadline,
    )
    .expect("cleanup")
}

fn assert_work_is_kept(workspace: &Path) {
    let read = |name: &str| fs::read_to_string(workspace.join(name)).expect(name);
    assert_eq!(read("source.txt"), "candidate\n");
    assert_eq!(read("notes.txt"), "untracked\n");
    assert!(workspace.join(".git").exists());
}

fn assert_retained(output: &ControllerScratchCleanupOutput, reason: &str) {
    let retained = &output.dependency_trees.retained_by_reason;
    assert!(retained.contains_key(reason), "{retained:?}");
}

#[test]
fn a_finished_dirty_workspace_loses_only_its_dependency_trees() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("finished");

    let preview = run_cleanup(false);
    assert_eq!(preview.mode, "dry_run");
    assert_eq!(preview.dependency_trees.candidate_count, 2);
    assert_eq!(preview.dependency_trees.removed_count, 0);
    assert_eq!(preview.dependency_trees.reclaimed_inodes, 0);
    assert!(workspace.join("deps/library/index.js").exists());
    assert!(workspace.join("packages/app/deps/index.js").exists());

    let applied = run_cleanup(true);
    let trees = &applied.dependency_trees;
    assert!(!workspace.join("deps").exists());
    assert!(!workspace.join("packages/app/deps").exists());
    assert_work_is_kept(&workspace);
    assert_eq!(trees.removed_count, 2);
    assert_eq!(
        trees.reclaimed_bytes,
        preview.dependency_trees.estimated_bytes
    );
    assert_eq!(
        trees.reclaimed_inodes,
        preview.dependency_trees.estimated_inodes
    );
    assert_eq!(applied.applied_count, 0, "no whole workspace was removed");
    assert_eq!(applied.reclaimed_bytes, 0);

    // Settled: a later pass does not look inside the workspace again.
    write(&workspace, "deps/index.js", "again\n");
    assert_eq!(run_cleanup(true).dependency_trees.candidate_count, 0);
    assert!(workspace.join("deps/index.js").exists());
}

/// #20938: recording progress needs an inode, freeing one must not.
#[test]
fn a_full_filesystem_does_not_stop_dependency_tree_reclamation() {
    let fixture = fixture();
    let first = fixture.finished_attempt("first");
    let second = fixture.finished_attempt("second");

    let output =
        crate::controller_scratch::tests::with_exhausted_index_writes(|| run_cleanup(true));

    assert_eq!(output.dependency_trees.removed_count, 4);
    for workspace in [&first, &second] {
        assert!(!workspace.join("deps").exists());
        assert_work_is_kept(workspace);
    }
}

#[test]
fn a_workspace_that_can_still_be_used_is_untouched() {
    let fixture = fixture();
    let observation = ObservationStore::open_initialized().expect("observation");
    let run = observation
        .start_run(NewRunRecordBuilder::new("test").build())
        .expect("run");
    let active = fixture.finished_attempt(&run.id);
    let owned = fixture.finished_attempt("live-owner");
    let index_path = index_path().expect("index path");
    with_index_lock(&index_path, || {
        let mut index = read_index_at_unlocked(&index_path)?;
        for resource in &mut index.resources {
            if resource.run_id == "live-owner" {
                resource.owner_pid = std::process::id();
            }
        }
        write_index_at_unlocked(&index_path, &index)
    })
    .expect("live owner");

    let output = run_cleanup(true);
    assert_eq!(output.dependency_trees.candidate_count, 0);
    assert_retained(&output, "owning run is still active");
    assert_retained(&output, "owner process is still running");
    assert!(active.join("deps/library/index.js").exists());
    assert!(owned.join("deps/library/index.js").exists());

    observation
        .finish_run(&run.id, RunStatus::Pass, None)
        .expect("finish run");
    run_cleanup(true);
    assert!(!active.join("deps").exists());
    assert!(owned.join("deps").exists());
}

/// A gate runs in the checkout without owning the lease.
#[cfg(unix)]
#[test]
fn a_live_process_in_the_workspace_retains_it() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("gated");
    let mut gate = std::process::Command::new("sleep")
        .arg("60")
        .current_dir(&workspace)
        .spawn()
        .expect("gate");

    let held = run_cleanup(true);
    let kept = workspace.join("deps").exists();
    gate.kill().expect("stop gate");
    gate.wait().expect("reap gate");

    assert!(kept);
    assert_retained(&held, "a live process uses this workspace");
    run_cleanup(true);
    assert!(!workspace.join("deps").exists());
}

/// The attempt is finished, but a queued Cook still names its checkout.
#[test]
fn a_fresh_declared_tree_is_reclaimed_only_after_the_cook_is_no_longer_live() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("continued");
    write(&workspace, "scope.marker", "fixture\n");
    write(&workspace, ".gitignore", "deps\ninstalled\n");
    write(&workspace, "installed/library.js", "dependency\n");
    let mut extension: homeboy_extension_contract::ExtensionManifest =
        serde_json::from_value(serde_json::json!({
            "name": "Fixture",
            "version": "1.0.0",
            "artifact_cleanup": { "declarations": [{
                "id": "installed-dependencies",
                "category": "dependencies",
                "path": "installed",
                "scopes": [{ "manifest_files": ["scope.marker"] }],
                "min_age_days": 1
            }] }
        }))
        .expect("extension manifest");
    extension.id = "fixture".into();
    homeboy_core::config::save(&extension).expect("save extension");
    let declaration = homeboy_core::cleanup::artifact_declarations(&workspace)
        .expect("artifact declarations")
        .into_iter()
        .find(|declaration| declaration.relative_path == "installed")
        .expect("installed tree declaration");
    assert_eq!(declaration.min_age_days, Some(1));

    // Upgraded indexes may still carry a retry from the retired age rule.
    let index_path = index_path().expect("index path");
    with_index_lock(&index_path, || {
        let mut index = read_index_at_unlocked(&index_path)?;
        let resource = index
            .resources
            .iter_mut()
            .find(|row| row.run_id == "continued")
            .expect("attempt lease");
        resource.dependency_trees = Some(DependencyTreeState {
            retry: Some(Retry {
                at: chrono::Utc::now().timestamp() + 86_400,
                reason: LEGACY_AGE_RETRY_REASON.into(),
            }),
            ..Default::default()
        });
        write_index_at_unlocked(&index_path, &index)
    })
    .expect("persist old retry");

    let request: crate::agent_task::AgentTaskRequest = serde_json::from_value(serde_json::json!({
        "task_id": "provider",
        "executor": { "backend": "fixture", "model": "fixture-model" },
        "instructions": "continue"
    }))
    .expect("request");
    let store = AgentTaskLifecycleStore::from_environment().expect("store");
    let mut plan = crate::agent_task_scheduler::AgentTaskPlan::new("continuation", vec![request]);
    store
        .submit_plan_with_runtime_admission(&plan, "continuation", |_| Ok(serde_json::json!({})))
        .expect("queued continuation");

    // The plan is rebound after admission, under a different run ID from the
    // lease. The fresh deletion proof must not trust the cached empty roots.
    let mut uses = WorkspaceUses::read();
    let resource = read_index_at_unlocked(&index_path)
        .unwrap()
        .resources
        .remove(0);
    assert_eq!(uses.block_reason(&resource), None);
    fs::write(store.controller_plan_path("continuation"), "{").unwrap();
    assert_eq!(
        uses.recheck(&resource),
        Some("live Cook ownership could not be read")
    );
    plan.tasks[0].workspace.root = Some(workspace.display().to_string());
    store.write_controller_plan("continuation", &plan).unwrap();
    assert_eq!(
        uses.recheck(&resource),
        Some("a live Cook or gate uses this workspace")
    );

    let output = run_cleanup(true);
    assert!(workspace.join("installed/library.js").exists());
    assert_retained(&output, "a live Cook or gate uses this workspace");

    crate::agent_task_lifecycle::cancel_run("continuation", None)
        .expect("cancel queued continuation");
    let output = run_cleanup(true);
    assert!(output
        .dependency_trees
        .trees
        .iter()
        .any(|tree| { tree.relative_path == "installed" && tree.removed }));
    assert!(!workspace.join("installed").exists());
    assert_work_is_kept(&workspace);
}

#[test]
fn a_replacement_gate_claim_keeps_the_finished_attempts_trees() {
    use crate::agent_task_lifecycle::{cancel_run, ClaimOutcome};

    let fixture = fixture();
    let run_id = "regated";
    let request = serde_json::from_value(serde_json::json!({
        "task_id": "provider",
        "executor": { "backend": "fixture", "model": "fixture-model" },
        "instructions": "edit"
    }))
    .expect("request");
    let store = AgentTaskLifecycleStore::from_environment().expect("store");
    store
        .submit_plan_with_runtime_admission(
            &crate::agent_task_scheduler::AgentTaskPlan::new(run_id, vec![request]),
            run_id,
            |_| Ok(serde_json::json!({})),
        )
        .expect("attempt record");
    cancel_run(run_id, None).expect("terminal attempt");
    let workspace = fixture.finished_attempt(run_id);
    let ClaimOutcome::Acquired(claim) = store
        .claim_cook_operation(
            run_id,
            &format!("verify-replacement:{run_id}"),
            Duration::from_secs(60),
        )
        .expect("replacement gate claim")
    else {
        panic!("replacement gate claim was not acquired");
    };

    let output = run_cleanup(true);
    assert_retained(&output, "a live Cook recovery uses this workspace");
    assert!(workspace.join("deps/library/index.js").exists());

    claim
        .complete(serde_json::Value::Null)
        .expect("finish claim");
    run_cleanup(true);
    assert!(!workspace.join("deps").exists());
    assert_work_is_kept(&workspace);
}

#[cfg(unix)]
#[test]
fn tracked_linked_and_nested_checkout_trees_are_kept() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("guarded");
    write(
        &workspace,
        "homeboy.json",
        r#"{"artifact_cleanup_paths":[":vend[or]\n","linked","parent/deps","nested","deps[1]"]}"#,
    );
    write(&workspace, ":vend[or]\n/library.php", "tracked\n");
    // A glob interpretation of deps[1] would match this unrelated source.
    write(&workspace, "deps1/library.php", "tracked\n");
    write(
        &workspace,
        ".gitignore",
        "deps\ndeps[[]1]\nlinked\nparent\nnested\n",
    );
    commit(&workspace);
    write(&workspace, "source.txt", "candidate\n");
    write(&workspace, "deps[1]/library.php", "ignored\n");
    write(&workspace, "nested/library/file.txt", "work\n");
    run_git(workspace.join("nested/library"), &["init"]);
    let outside = fixture.data.join("outside");
    write(&outside, "deps/file.txt", "outside\n");
    std::os::unix::fs::symlink(&outside, workspace.join("linked")).expect("link");
    std::os::unix::fs::symlink(&outside, workspace.join("parent")).expect("parent link");
    std::os::unix::fs::symlink(&outside, workspace.join("deps[1]/escape")).expect("inner link");

    let output = run_cleanup(true);
    assert!(!workspace.join("deps[1]").exists());
    assert!(workspace.join(":vend[or]\n/library.php").exists());
    assert!(workspace.join("deps1/library.php").exists());
    assert_retained(&output, "artifact path contains files tracked by Git");
    assert!(workspace.join("nested/library/file.txt").exists());
    assert!(workspace.join("linked").exists());
    assert!(outside.join("deps/file.txt").exists());
    assert_eq!(output.dependency_trees.removed_count, 1);
    assert_retained(&output, "tree is a symlink or is reached through one");
    assert_retained(&output, "tree contains a nested Git checkout");
}

#[test]
fn setup_outlasts_pass_but_dependency_trees_are_inspected_and_removed() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("bounded");
    for entry in 0..32 {
        write(
            &workspace,
            &format!("deps/library/{entry}.js"),
            "dependency\n",
        );
    }
    // Already expired at entry: deterministic equivalent of setup consuming
    // the entire pass budget before the first admitted tree can start.
    let mut removed = 0;
    let mut reclaimed = 0;
    for _ in 0..3 {
        let output = run_cleanup_until(true, Some(Instant::now()));
        removed += output.dependency_trees.removed_count;
        reclaimed += output.dependency_trees.reclaimed_inodes;
        if output.dependency_trees.complete {
            break;
        }
    }
    assert_eq!(removed, 2);
    assert_eq!(reclaimed, 37);
    assert!(!workspace.join("deps").exists());
    assert!(!workspace.join("packages/app/deps").exists());
    assert_work_is_kept(&workspace);
    let index = read_index_at_unlocked(&index_path().unwrap()).unwrap();
    assert!(index.resources[0]
        .dependency_trees
        .as_ref()
        .unwrap()
        .inspection
        .is_none());
}

thread_local! {
    pub(super) static EXPIRE_BETWEEN_TREES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[test]
fn expired_slice_resumes_after_a_retained_tree() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("nested-first");
    run_git(workspace.join("deps/library"), &["init"]);
    let mut inspected = 0;
    for _ in 0..3 {
        // Let the first inspection use its working slice, but exercise an
        // expired deadline before the next tree without relying on timing.
        EXPIRE_BETWEEN_TREES.set(true);
        let output = run_cleanup_until(true, Some(Instant::now()));
        EXPIRE_BETWEEN_TREES.set(false);
        inspected += output.dependency_trees.inspected_inodes;
        if !workspace.join("packages/app/deps").exists() {
            break;
        }
    }
    assert!(!workspace.join("packages/app/deps").exists());
    assert!(workspace.join("deps/library/.git").exists());
    assert!(workspace.join("deps/library/index.js").exists());
    assert!(inspected > 2, "count completed inspections too");
    assert_work_is_kept(&workspace);
}

#[test]
fn whole_removal_skips_tree_inspection_and_compacts_missing_rows() {
    let fixture = fixture();
    let workspace = fixture.finished_attempt("whole");
    let missing = fixture.finished_attempt("already-gone");
    let index_path = index_path().unwrap();
    let mut index = read_index_at_unlocked(&index_path).unwrap();
    for resource in &mut index.resources {
        resource.ephemeral = true;
        resource.terminal_evidence =
            Some(serde_json::json!({"large_unused_record": "x".repeat(4096)}));
        resource.dependency_trees = Some(
            serde_json::from_value(serde_json::json!({
                "inspection": {
                    "relative_path": "deps",
                    "pending": [workspace.join("deps/library/index.js")],
                    "bytes": 0, "inodes": 0, "nested_checkout": false
                }
            }))
            .unwrap(),
        );
    }
    write_index_at_unlocked(&index_path, &index).unwrap();
    fs::remove_dir_all(missing.parent().unwrap()).unwrap();
    let output = cleanup(
        ControllerScratchCleanupOptions {
            apply: true,
            limit: 20,
            full: true,
            retention_override_seconds: Some(0),
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(output.applied_count, 1);
    assert_eq!(output.dependency_trees.candidate_count, 0);
    assert!(!workspace.parent().unwrap().exists());
    let index = read_index_at_unlocked(&index_path).unwrap();
    assert_eq!(index.resources.len(), 2);
    for resource in index.resources {
        assert!(resource.dependency_trees.is_none());
        assert!(resource.terminal_evidence.is_none());
    }
}

/// Inodes alone shorten the window, and only the window.
#[test]
fn low_inodes_shorten_the_window_and_keep_every_guard() {
    let clean_attempt = |fixture: &Fixture| {
        let workspace = fixture.finished_attempt("clean");
        let remote = fixture.data.join("remote.git");
        run_git(
            &fixture.data,
            &["init", "--bare", remote.to_str().expect("remote")],
        );
        commit(&workspace);
        run_git(
            &workspace,
            &["remote", "add", "origin", remote.to_str().expect("remote")],
        );
        run_git(&workspace, &["push", "-u", "origin", "main"]);
        workspace
    };

    let ample = fixture();
    let clean = clean_attempt(&ample);
    let output = run_cleanup(true);
    assert!(output.dependency_trees.recovery_window.is_none());
    assert!(clean.join("source.txt").exists(), "still inside its window");
    drop(ample);

    let low = fixture_with(low_inodes());
    let clean = clean_attempt(&low);
    let dirty = low.finished_attempt("dirty");
    let observation = ObservationStore::open_initialized().expect("observation");
    let run = observation
        .start_run(NewRunRecordBuilder::new("test").build())
        .expect("run");
    let active = low.finished_attempt(&run.id);

    let preview = run_cleanup(false);
    assert_eq!(preview.candidate_count, 0);
    assert!(clean.join("deps").exists());

    let trees = run_cleanup(true);
    assert!(
        !trees.dependency_trees.complete,
        "newly settled leases need a pressure pass"
    );
    assert!(!trees.dependency_trees.paused_tree);
    assert!(clean.join("source.txt").exists());
    let output = run_cleanup(true);
    let window = output.dependency_trees.recovery_window.expect("pressure");
    assert_eq!(window.capacity, CapacityStatus::Warning);
    assert_eq!(output.applied_count, 1);
    assert!(!clean.exists());
    assert_work_is_kept(&dirty);
    assert!(!dirty.join("deps").exists());
    assert!(active.join("deps/library/index.js").exists());
}
