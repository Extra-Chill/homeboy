//! End-to-end proof that a bare `homeboy cleanup --apply` reclaims Homeboy
//! scratch discovered from disk, not only what the registry recorded (#19627).

use std::path::{Path, PathBuf};

use std::time::{Duration, SystemTime};

use homeboy::core::test_support::{with_isolated_home, write_component_registration};
use serde_json::Value;

use super::*;

/// Age the files that record a worktree's `HEAD` movement, so the idle floor
/// is met by fixture worktrees created a moment ago.
fn backdate_worktree_activity(worktree: &Path) {
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let git_dir = PathBuf::from(
        homeboy_test_support::git::output(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        )
        .trim(),
    );
    for path in [git_dir.join("HEAD"), git_dir.join("logs/HEAD")] {
        if let Ok(file) = std::fs::File::open(&path) {
            let _ = file.set_modified(old);
        }
    }
}

fn args(apply: bool) -> CleanupArgs {
    args_for(
        apply,
        vec![
            CleanupCategoryArg::RepoArtifacts,
            CleanupCategoryArg::TaskWorktrees,
        ],
    )
}

fn args_for(apply: bool, include: Vec<CleanupCategoryArg>) -> CleanupArgs {
    CleanupArgs {
        apply,
        include,
        exclude: Vec::new(),
        include_untagged: false,
        older_than_days: None,
        runtime_tmp_managed_older_than_days: None,
        limit: None,
        full: true,
        cursor: None,
        command: None,
    }
}

fn category<'a>(output: &'a Value, name: &str) -> &'a Value {
    output["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .find(|category| category["category"] == name)
        .unwrap_or_else(|| panic!("{name} category missing: {output:#}"))
}

fn planned_worktrees(task_worktrees: &Value) -> Vec<PathBuf> {
    task_worktrees["output"]["candidates"]
        .as_array()
        .expect("task worktree candidates")
        .iter()
        .filter_map(|candidate| candidate["record"]["worktree_path"].as_str())
        .map(|path| std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path)))
        .collect()
}

#[test]
fn bare_cleanup_apply_reclaims_clean_pushed_unrecorded_worktrees_and_their_targets() {
    with_isolated_home(|home| {
        let base = std::fs::canonicalize(home.path()).unwrap().join("dev");
        let remote = base.join("remote.git");
        let repo = base.join("repo");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        homeboy_test_support::git::output(&remote, &["init", "--bare", "-b", "main"]);
        homeboy_test_support::git::output(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        homeboy_test_support::git::output(&repo, &["add", ".gitignore"]);
        homeboy_test_support::git::output(&repo, &["commit", "-m", "initial"]);
        homeboy_test_support::git::output(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        homeboy_test_support::git::output(&repo, &["push", "-u", "origin", "main"]);

        // Clean, pushed, and unknown to the task-worktree registry.
        let clean = base.join("wt-clean");
        homeboy_test_support::git::output(
            &repo,
            &["worktree", "add", "-b", "clean", clean.to_str().unwrap()],
        );
        homeboy_test_support::git::output(&clean, &["push", "-u", "origin", "clean"]);
        let target = clean.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(target.join("debug/app"), vec![7u8; 64 * 1024]).unwrap();

        // A commit no remote ref reaches.
        let unpushed = base.join("wt-unpushed");
        homeboy_test_support::git::output(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "unpushed",
                unpushed.to_str().unwrap(),
            ],
        );
        std::fs::write(unpushed.join("work.txt"), "local only\n").unwrap();
        homeboy_test_support::git::output(&unpushed, &["add", "work.txt"]);
        homeboy_test_support::git::output(&unpushed, &["commit", "-m", "local work"]);

        // Untracked, non-ignored work.
        let dirty = base.join("wt-dirty");
        homeboy_test_support::git::output(
            &repo,
            &["worktree", "add", "-b", "dirty", dirty.to_str().unwrap()],
        );
        std::fs::write(dirty.join("notes.txt"), "uncommitted\n").unwrap();

        // Clean and pushed, but touched inside the idle floor.
        let fresh = base.join("wt-fresh");
        homeboy_test_support::git::output(
            &repo,
            &["worktree", "add", "-b", "fresh", fresh.to_str().unwrap()],
        );
        homeboy_test_support::git::output(&fresh, &["push", "-u", "origin", "fresh"]);

        // A worktree directory deleted outside Git leaves a stale entry.
        let vanished = base.join("wt-vanished");
        homeboy_test_support::git::output(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "vanished",
                vanished.to_str().unwrap(),
            ],
        );
        std::fs::remove_dir_all(&vanished).unwrap();

        for worktree in [&clean, &unpushed, &dirty] {
            backdate_worktree_activity(worktree);
        }
        write_component_registration(home.path(), "repo", &repo);

        // Clean, pushed, and recorded in the task-worktree registry.
        let recorded = base.join("repo@recorded");
        homeboy_test_support::git::output(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "recorded",
                recorded.to_str().unwrap(),
            ],
        );
        homeboy_test_support::git::output(&recorded, &["push", "-u", "origin", "recorded"]);
        std::fs::write(recorded.join("payload.bin"), vec![3u8; 16 * 1024]).unwrap();
        homeboy_test_support::git::output(&recorded, &["add", "payload.bin"]);
        homeboy_test_support::git::output(&recorded, &["commit", "-m", "payload"]);
        homeboy_test_support::git::output(&recorded, &["push"]);
        homeboy::core::worktree::import(homeboy::core::worktree::WorktreeImportOptions {
            component_id: "repo".to_string(),
            handle: "repo@recorded".to_string(),
            path: recorded.display().to_string(),
            branch: "recorded".to_string(),
            base_ref: "origin/main".to_string(),
            task_url: None,
            owner_run_ref: None,
            cleanup_policy: homeboy::core::worktree::CleanupPolicy::RemoveWhenSafe,
            created_at: None,
        })
        .expect("record the worktree");

        let plan = cleanup_inventory_with_deadline(args(false), None)
            .expect("dry-run cleanup")
            .output;
        let artifacts = category(&plan, "repo_artifacts");
        assert!(
            artifacts["estimated_bytes"].as_u64().unwrap_or(0) >= 64 * 1024,
            "repo_artifacts must count the clean worktree's target: {plan:#}"
        );
        let planned_category = category(&plan, "task_worktrees");
        let planned = planned_worktrees(planned_category);
        assert_eq!(planned, vec![recorded.clone(), clean.clone()], "{plan:#}");
        let candidate_bytes: Vec<u64> = planned_category["output"]["candidates"]
            .as_array()
            .expect("task worktree candidates")
            .iter()
            .map(|candidate| candidate["estimated_bytes"].as_u64().unwrap_or(0))
            .collect();
        assert!(
            candidate_bytes.iter().all(|bytes| *bytes > 0),
            "recorded and unrecorded candidates are both sized in the plan: {plan:#}"
        );
        assert!(
            candidate_bytes[0] >= 16 * 1024,
            "the recorded candidate's size includes its files: {plan:#}"
        );
        assert_eq!(
            planned_category["estimated_bytes"].as_u64(),
            Some(candidate_bytes.iter().sum::<u64>()),
            "the category total is the sum of its candidates: {plan:#}"
        );
        assert!(clean.exists(), "a dry run must not remove anything");
        assert!(recorded.exists(), "a dry run must not remove anything");

        let applied = cleanup_inventory_with_deadline(args(true), None)
            .expect("apply cleanup")
            .output;
        assert!(
            category(&applied, "repo_artifacts")["reclaimed_bytes"]
                .as_u64()
                .unwrap_or(0)
                >= 64 * 1024,
            "{applied:#}"
        );
        let task_worktrees = category(&applied, "task_worktrees");
        assert_eq!(
            planned_worktrees(task_worktrees),
            vec![recorded.clone(), clean.clone()]
        );
        assert_eq!(
            task_worktrees["reclaimed_bytes"], task_worktrees["estimated_bytes"],
            "the summary reports what apply freed: {applied:#}"
        );
        assert!(task_worktrees["reclaimed_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(task_worktrees["applied_count"].as_u64().unwrap_or(0) >= 1);
        assert!(!clean.exists(), "{applied:#}");
        assert!(!recorded.exists(), "{applied:#}");
        assert!(unpushed.join("work.txt").exists());
        assert!(dirty.join("notes.txt").exists());
        assert!(
            fresh.exists(),
            "the idle floor keeps recently used worktrees"
        );
        let listing =
            homeboy_test_support::git::output(&repo, &["worktree", "list", "--porcelain"]);
        assert!(!listing.contains("wt-clean"), "{listing}");
        assert!(!listing.contains("wt-vanished"), "apply prunes: {listing}");
        assert!(listing.contains("wt-unpushed") && listing.contains("wt-dirty"));
    });
}

const CARGO_CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by cargo.\n";

/// A Cargo target as `CARGO_TARGET_DIR=<dir> cargo build` leaves it.
fn caller_cargo_target(dir: &Path) {
    std::fs::create_dir_all(dir.join("debug/.fingerprint")).unwrap();
    std::fs::write(dir.join("CACHEDIR.TAG"), CARGO_CACHEDIR_TAG).unwrap();
    std::fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
    std::fs::write(dir.join("debug/.cargo-lock"), "").unwrap();
    std::fs::write(dir.join("debug/app"), vec![7u8; 64 * 1024]).unwrap();
}

/// Age a target's activity evidence: the directory, its top-level entries and
/// each profile's `.fingerprint`.
fn backdate_cargo_target(dir: &Path) {
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let mut paths = vec![dir.join("debug/.fingerprint")];
    paths.extend(
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path()),
    );
    paths.push(dir.to_path_buf());
    for path in paths {
        std::fs::File::open(&path)
            .and_then(|file| file.set_modified(old))
            .unwrap_or_else(|error| panic!("backdate {}: {error}", path.display()));
    }
}

fn candidate_paths(category: &Value) -> Vec<PathBuf> {
    category["output"]["candidates"]
        .as_array()
        .expect("caller cargo target candidates")
        .iter()
        .filter_map(|candidate| candidate["path"].as_str())
        .map(PathBuf::from)
        .collect()
}

#[test]
fn bare_cleanup_reclaims_idle_caller_created_cargo_targets_under_temp_roots() {
    with_isolated_home(|home| {
        let tmp = std::fs::canonicalize(home.path()).unwrap().join("os-tmp");
        let triage = tmp.join("triage");
        std::fs::create_dir_all(&triage).unwrap();
        let _tmpdir = homeboy::core::test_support::EnvVarGuard::set("TMPDIR", &tmp);

        // Idle for a month: reclaimable.
        let idle = triage.join("tgt-idle");
        caller_cargo_target(&idle);
        backdate_cargo_target(&idle);
        // Built a moment ago: inside the idle floor.
        let fresh = triage.join("tgt-fresh");
        caller_cargo_target(&fresh);
        // Old, but a Cargo build holds its lock right now.
        let building = triage.join("tgt-building");
        caller_cargo_target(&building);
        backdate_cargo_target(&building);
        let lock = std::fs::File::open(building.join("debug/.cargo-lock")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            assert_eq!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
        }
        // Old, but inside a Git worktree: `repo-artifacts` owns it.
        let repo = tmp.join("checkout");
        std::fs::create_dir_all(&repo).unwrap();
        homeboy_test_support::git::output(&repo, &["init", "-b", "main"]);
        let in_worktree = repo.join("target");
        caller_cargo_target(&in_worktree);
        backdate_cargo_target(&in_worktree);

        // A bare sweep selects the category.
        let selection = CleanupCategorySelection::new(Vec::new(), Vec::new());
        assert!(selection.includes(CleanupCategoryArg::CallerCargoTargets));
        let include = vec![CleanupCategoryArg::CallerCargoTargets];

        let plan = cleanup_inventory_with_deadline(args_for(false, include.clone()), None)
            .expect("dry-run cleanup")
            .output;
        let planned = category(&plan, "caller_cargo_targets");
        assert_eq!(candidate_paths(planned), vec![idle.clone()], "{plan:#}");
        assert!(
            planned["estimated_bytes"].as_u64().unwrap_or(0) >= 64 * 1024,
            "{plan:#}"
        );
        assert!(idle.exists(), "a dry run must not remove anything");

        let applied = cleanup_inventory_with_deadline(args_for(true, include), None)
            .expect("apply cleanup")
            .output;
        let reclaimed = category(&applied, "caller_cargo_targets");
        assert_eq!(
            candidate_paths(reclaimed),
            vec![idle.clone()],
            "{applied:#}"
        );
        assert!(
            reclaimed["reclaimed_bytes"].as_u64().unwrap_or(0) >= 64 * 1024,
            "{applied:#}"
        );
        assert_eq!(reclaimed["reclaimed_bytes"], reclaimed["estimated_bytes"]);
        assert!(!idle.exists(), "{applied:#}");
        assert!(fresh.exists(), "the idle floor keeps a fresh target");
        assert!(building.exists(), "a held build lock keeps the target");
        assert!(
            in_worktree.exists(),
            "worktree targets belong to repo-artifacts"
        );
        drop(lock);
    });
}
