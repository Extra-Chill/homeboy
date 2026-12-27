//! End-to-end proof that a bare `homeboy cleanup --apply` reclaims Homeboy
//! scratch discovered from disk, not only what the registry recorded (#19627).

use std::path::{Path, PathBuf};

use std::time::{Duration, SystemTime};

use homeboy::core::test_support::{with_isolated_home, write_component_registration};
use serde_json::Value;

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    homeboy_test_support::git::GitFixture::with_identity(
        dir,
        "Homeboy Test",
        "homeboy@example.test",
    )
    .output(args)
}

/// Age the files that record a worktree's `HEAD` movement, so the idle floor
/// is met by fixture worktrees created a moment ago.
fn backdate_worktree_activity(worktree: &Path) {
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let git_dir = PathBuf::from(
        git(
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
fn automatic_retention_resumes_repo_artifacts_across_registered_roots() {
    with_isolated_home(|home| {
        let mut config = defaults::load_config();
        // Bound the page deterministically, without relying on Git being slow.
        config.retention.limit = 1;
        config.retention.reconstructable_artifact_days = 2;
        config.retention.reconstructable_artifact_reserve_bytes = 0;
        defaults::save_config(&config).expect("save retention policy");

        let old = SystemTime::now() - Duration::from_secs(3 * 86_400);
        let mut eligible = Vec::new();
        let mut protected = Vec::new();
        for index in 0..3 {
            let component = format!("repo-{index}");
            let repo = home.path().join(&component);
            std::fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
            git(&repo, &["add", ".gitignore"]);
            git(&repo, &["commit", "-m", "initial"]);
            write_component_registration(home.path(), &component, &repo);

            for branch in ["old", "fresh"] {
                let handle = format!("{component}@{branch}");
                let worktree = home.path().join(&handle);
                git(
                    &repo,
                    &["worktree", "add", "-b", branch, worktree.to_str().unwrap()],
                );
                let run = format!("finished-{handle}");
                homeboy::core::worktree::import(homeboy::core::worktree::WorktreeImportOptions {
                    component_id: component.clone(),
                    handle: handle.clone(),
                    path: worktree.display().to_string(),
                    branch: branch.into(),
                    base_ref: "main".into(),
                    task_url: None,
                    owner_run_ref: Some(run.clone()),
                    cleanup_policy: homeboy::core::worktree::CleanupPolicy::PreserveOnFailure,
                    created_at: None,
                })
                .expect("register linked worktree");
                homeboy::core::worktree::finalize_provider_lifecycle(
                    &handle,
                    &run,
                    homeboy::core::worktree_provider::WorktreeTerminalDisposition::Succeeded,
                )
                .expect("finalize worktree owner");
                let target = write_retention_target(&worktree);
                if branch == "old" {
                    backdate_retention_target(&target, old);
                    eligible.push(target);
                } else {
                    protected.push(target);
                }
            }
            let caller_target = write_retention_target(&repo);
            backdate_retention_target(&caller_target, old);
            protected.push(caller_target);
        }

        let mut last_cursor = Value::Null;
        let mut completed = false;
        let mut reclaimed = 0;
        for page in 0..12 {
            let (output, _) = automatic_retention().expect("controller retention pass");
            let artifacts = &output["repo_artifacts"];
            if artifacts["status"] == "deferred" {
                continue;
            }
            assert_eq!(artifacts["inspected_count"], 1, "{artifacts:#}");
            let cursor = &artifacts["next_cursor"];
            assert_ne!(cursor, &last_cursor, "pass {page} must advance");
            let store =
                homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()
                    .unwrap();
            let record = store
                .coordination_record(cleanup::AUTOMATIC_RETENTION_NAMESPACE, "controller")
                .unwrap()
                .expect("controller coordination record");
            assert_eq!(cursor, &record.payload["repo_artifacts_cursor"]);
            reclaimed += artifacts["applied_count"].as_u64().unwrap();
            if artifacts["scan_complete"] == true {
                assert!(cursor.is_null(), "a complete sweep clears the cursor");
                completed = true;
                break;
            }
            assert_eq!(
                output["status"], "partial",
                "incomplete inventory must be visible"
            );
            last_cursor = cursor.clone();
        }
        assert!(completed, "the bounded pages must finish the inventory");
        assert_eq!(reclaimed, eligible.len() as u64);
        assert!(eligible.iter().all(|target| !target.exists()));
        assert!(protected.iter().all(|target| target.exists()));

        let first_target = write_retention_target(eligible[0].parent().unwrap());
        backdate_retention_target(&first_target, old);
        for _ in 0..4 {
            automatic_retention().expect("next sweep");
            if !first_target.exists() {
                break;
            }
        }
        assert!(!first_target.exists());
    });
}

#[test]
fn automatic_retention_output_fits_workflow_step() {
    use homeboy::core::daemon::workflow_job::MAX_OUTPUT_BYTES;

    with_isolated_home(|home| {
        let mut config = defaults::load_config();
        config.retention.limit = 2;
        config.retention.runtime_tmp_days = 2;
        defaults::save_config(&config).expect("save retention policy");

        let root = engine::temp::runtime_tmp_root().expect("runtime root");
        std::fs::create_dir_all(&root).unwrap();
        // Fresh entries are inspected but do not use the mutation budget.
        let fresh = 750;
        for index in 0..fresh {
            std::fs::write(
                root.join(format!("a-{index:04}-{}", "x".repeat(200))),
                b"fresh",
            )
            .unwrap();
        }
        // Both the aggregate runtime-tmp category and the dedicated owner
        // get a turn. Leave enough expired entries for the latter to page.
        for index in 0..5 {
            let path = root.join(format!("z-{index}"));
            std::fs::write(&path, b"old").unwrap();
            std::fs::File::open(path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(3 * 86_400))
                .unwrap();
        }

        let mut args = args_for(false, vec![]);
        args.command = Some(CleanupCommand::AutomaticRetention);
        let result = run(args, homeboy::cli_surface::Placement::Local);
        let (output, exit_code) = result.expect("automatic retention");
        assert_eq!(exit_code, 0);
        let step_output = home.path().join("step-output.json");
        crate::commands::utils::response::write_json_to_file_for_identity(
            &Ok(output.clone()),
            step_output.to_str().unwrap(),
            exit_code,
            &crate::commands::utils::response::CommandIdentity {
                command: "cleanup".into(),
                operation: Some("automatic-retention".into()),
            },
            None,
        );
        let bytes = std::fs::metadata(step_output).unwrap().len();
        assert!(
            bytes < MAX_OUTPUT_BYTES,
            "workflow output was {bytes} bytes"
        );

        let runtime = &output["cleanup"]["runtime_tmp"];
        assert_eq!(runtime["cleanup"]["inspected_count"], fresh + 2);
        assert_eq!(runtime["cleanup"]["removed_count"], 2);
        assert_eq!(runtime["reclaimed_bytes"], 6);
        assert!(runtime["next_cursor"].is_string());
        let detail = std::fs::read(output["detail_file"].as_str().expect("detail file")).unwrap();
        assert!(detail.len() > MAX_OUTPUT_BYTES as usize);
        let detail: Value = serde_json::from_slice(&detail).unwrap();
        let nested = |value: &Value| -> (usize, u64) {
            let row = category(&value["cleanup"]["categories"], "runtime_tmp");
            (
                row["output"]["rows"].as_array().unwrap().len(),
                row["output"]["rows_truncation"]["omitted_items"]
                    .as_u64()
                    .unwrap_or_default(),
            )
        };
        let (shown, omitted) = nested(&output);
        assert!(shown <= OutputBudget::COLLECTION.max_items);
        assert_eq!(shown as u64 + omitted, (fresh + 2) as u64);
        assert_eq!(nested(&detail), (fresh + 2, 0));

        let full_runtime = &detail["cleanup"]["runtime_tmp"];
        assert_eq!(runtime["next_cursor"], full_runtime["next_cursor"]);
        let rows = runtime["cleanup"]["rows"].as_array().unwrap().len();
        assert!(rows <= OutputBudget::COLLECTION.max_items);
        assert_eq!(
            full_runtime["cleanup"]["rows"].as_array().unwrap().len(),
            fresh + 2
        );
        assert_eq!(
            runtime["cleanup"]["rows_truncation"]["omitted_items"],
            fresh + 2 - rows
        );
    });
}

fn write_retention_target(worktree: &Path) -> PathBuf {
    let target = worktree.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(target.join("artifact"), "rebuildable").unwrap();
    target
}

fn backdate_retention_target(target: &Path, old: SystemTime) {
    for path in [
        target.to_path_buf(),
        target.join("artifact"),
        target.join("CACHEDIR.TAG"),
    ] {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
}

fn cook_baseline_repo(home: &Path) -> PathBuf {
    let repo = home.join("source");
    let remote = home.join("remote.git");
    std::fs::create_dir(&repo).unwrap();
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]);
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("payload"), vec![7; 16 * 1024]).unwrap();
    std::fs::write(repo.join("tracked"), "another tracked file").unwrap();
    git(&repo, &["add", "payload", "tracked"]);
    git(&repo, &["commit", "-m", "initial"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-u", "origin", "main"]);
    repo
}

fn make_cook_baseline(repo: &Path, name: &str) -> PathBuf {
    let path = homeboy::core::artifacts::root()
        .unwrap()
        .join(homeboy::core::worktree::cook_baselines::COOK_BASELINE_DIR)
        .join(name);
    git(
        repo,
        &[
            "worktree",
            "add",
            "--detach",
            path.to_str().unwrap(),
            "main",
        ],
    );
    path.canonicalize().unwrap()
}

#[test]
fn bare_cleanup_reclaims_idle_cook_baselines() {
    with_isolated_home(|home| {
        let repo = cook_baseline_repo(home.path());
        let make_baseline = |name| make_cook_baseline(&repo, name);
        let idle = make_baseline("baseline-a-idle");
        git(
            &idle,
            &[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@localhost",
                "commit",
                "--allow-empty",
                "-m",
                "homeboy: current Cook baseline",
            ],
        );
        let fresh = make_baseline("baseline-b-fresh");
        let human = make_baseline("baseline-c-human");
        // A Homeboy-looking subject alone must not authorize removal.
        git(
            &human,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "homeboy: current Cook baseline",
            ],
        );
        let pinned = make_baseline("baseline-d-pinned");
        git(
            &pinned,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "Candidate using the configured author",
            ],
        );
        let candidate_ref = "refs/homeboy/candidates/fixture";
        git(&pinned, &["update-ref", candidate_ref, "HEAD"]);
        let candidate = git(&pinned, &["rev-parse", "HEAD"]);
        for baseline in [&idle, &human, &pinned] {
            backdate_worktree_activity(baseline);
        }

        let run_cleanup = |args| run(args, homeboy::cli_surface::Placement::Local).unwrap().0;
        let plan = run_cleanup(args_for(false, Vec::new()));
        let plan = category(&plan, "cook_baselines");
        let candidates = plan["output"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{plan:#}");
        assert_eq!(candidates[0]["path"], idle.to_str().unwrap());
        assert!(candidates[0]["estimated_bytes"].as_u64().unwrap() >= 16 * 1024);
        assert_eq!(candidates[1]["path"], pinned.to_str().unwrap());
        let skipped = plan["output"]["skipped"].as_array().unwrap();
        for (path, reason) in [
            (&fresh, "within_idle_floor"),
            (&human, "unpreserved_human_commit"),
        ] {
            assert!(
                skipped
                    .iter()
                    .any(|row| row["path"] == path.to_str().unwrap() && row["reason"] == reason),
                "{plan:#}"
            );
        }

        let baselines = <CleanupCategoryArg as clap::ValueEnum>::from_str("cook-baselines", false)
            .expect("baseline cleanup category");
        let mut cursor = None;
        for _ in 0..4 {
            let mut args = args_for(true, vec![baselines]);
            args.limit = Some(1);
            args.cursor = cursor.clone();
            let result = run_cleanup(args);
            let page = category(&result, "cook_baselines");
            assert!(
                !idle.exists(),
                "first page should already remove the idle baseline"
            );
            if cursor.is_none() {
                assert!(page["reclaimed_bytes"].as_u64().unwrap() >= 16 * 1024);
            }
            let next = page["output"]["next_cursor"].as_str().map(str::to_owned);
            if let Some(next) = &next {
                assert!(cursor.as_ref().is_none_or(|after| next > after));
            }
            cursor = next;
        }
        assert!(cursor.is_none());
        assert!(!pinned.exists());
        assert!(fresh.exists() && human.exists());
        assert_eq!(git(&repo, &["rev-parse", candidate_ref]), candidate);
        assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains(idle.to_str().unwrap()));
    });
}

#[test]
fn sweep_finishes_an_interrupted_baseline_removal() {
    with_isolated_home(|home| {
        let repo = cook_baseline_repo(home.path());
        let interrupted = |name| {
            let path = make_cook_baseline(&repo, name);
            std::fs::remove_file(path.join("payload")).unwrap();
            backdate_worktree_activity(&path);
            path
        };
        let idle = interrupted("baseline-interrupted");
        let modified = interrupted("baseline-modified");
        std::fs::write(modified.join("tracked"), "local edit").unwrap();
        let untracked = interrupted("baseline-untracked");
        std::fs::write(untracked.join("new-file"), "untracked work").unwrap();
        let staged = interrupted("baseline-staged");
        git(&staged, &["rm", "tracked"]);
        let intent = interrupted("baseline-intent-to-add");
        std::fs::write(intent.join("new-file"), "not in HEAD").unwrap();
        git(&intent, &["add", "-N", "new-file"]);
        std::fs::remove_file(intent.join("new-file")).unwrap();

        let args = args_for(true, vec![CleanupCategoryArg::CookBaselines]);
        let (output, exit_code) = run(args, homeboy::cli_surface::Placement::Local).unwrap();
        assert_eq!(exit_code, 0);
        let page = category(&output, "cook_baselines");
        assert_eq!(
            page["output"]["applied"][0]["path"],
            idle.to_str().unwrap(),
            "{page:#}"
        );
        assert!(!idle.exists());
        assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains(idle.to_str().unwrap()));
        let skipped = page["output"]["skipped"].as_array().unwrap();
        for path in [modified, untracked, staged, intent] {
            assert!(path.is_dir());
            assert!(
                skipped
                    .iter()
                    .any(|row| row["path"] == path.to_str().unwrap()
                        && row["reason"] == "dirty_worktree"),
                "{page:#}"
            );
        }
    });
}

#[test]
fn sweep_reclaims_an_idle_repro_baseline() {
    with_isolated_home(|home| {
        let repo = cook_baseline_repo(home.path());
        let idle = make_cook_baseline(&repo, "gate-repro-x/base");
        let fresh = make_cook_baseline(&repo, "gate-repro-fresh/base");
        let occupied = make_cook_baseline(&repo, "gate-baseline-occupied/base");
        let other = occupied.parent().unwrap().join("keep");
        std::fs::write(&other, "other holder contents").unwrap();
        backdate_worktree_activity(&idle);
        backdate_worktree_activity(&occupied);

        let args = args_for(true, vec![CleanupCategoryArg::CookBaselines]);
        let (output, exit_code) = run(args, homeboy::cli_surface::Placement::Local).unwrap();
        assert_eq!(exit_code, 0);
        let page = category(&output, "cook_baselines");
        assert!(!idle.parent().unwrap().exists(), "{page:#}");
        assert!(!occupied.exists(), "{page:#}");
        assert_eq!(
            std::fs::read_to_string(other).unwrap(),
            "other holder contents"
        );
        assert!(fresh.is_dir(), "{page:#}");
        let skipped = page["output"]["skipped"].as_array().unwrap();
        assert!(
            skipped
                .iter()
                .any(|row| row["path"] == fresh.to_str().unwrap()
                    && row["reason"] == "within_idle_floor"),
            "{page:#}"
        );
    });
}

#[test]
fn bare_cleanup_apply_reclaims_clean_pushed_unrecorded_worktrees_and_their_targets() {
    with_isolated_home(|home| {
        let base = std::fs::canonicalize(home.path()).unwrap().join("dev");
        let remote = base.join("remote.git");
        let repo = base.join("repo");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&remote, &["init", "--bare", "-b", "main"]);
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["commit", "-m", "initial"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-u", "origin", "main"]);

        // Clean, pushed, and unknown to the task-worktree registry.
        let clean = base.join("wt-clean");
        git(
            &repo,
            &["worktree", "add", "-b", "clean", clean.to_str().unwrap()],
        );
        git(&clean, &["push", "-u", "origin", "clean"]);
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
        git(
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
        git(&unpushed, &["add", "work.txt"]);
        git(&unpushed, &["commit", "-m", "local work"]);

        // Untracked, non-ignored work.
        let dirty = base.join("wt-dirty");
        git(
            &repo,
            &["worktree", "add", "-b", "dirty", dirty.to_str().unwrap()],
        );
        std::fs::write(dirty.join("notes.txt"), "uncommitted\n").unwrap();

        // Clean and pushed, but touched inside the idle floor.
        let fresh = base.join("wt-fresh");
        git(
            &repo,
            &["worktree", "add", "-b", "fresh", fresh.to_str().unwrap()],
        );
        git(&fresh, &["push", "-u", "origin", "fresh"]);

        // A worktree directory deleted outside Git leaves a stale entry.
        let vanished = base.join("wt-vanished");
        git(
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
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "recorded",
                recorded.to_str().unwrap(),
            ],
        );
        git(&recorded, &["push", "-u", "origin", "recorded"]);
        std::fs::write(recorded.join("payload.bin"), vec![3u8; 16 * 1024]).unwrap();
        git(&recorded, &["add", "payload.bin"]);
        git(&recorded, &["commit", "-m", "payload"]);
        git(&recorded, &["push"]);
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
        let listing = git(&repo, &["worktree", "list", "--porcelain"]);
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
        git(&repo, &["init", "-b", "main"]);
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
