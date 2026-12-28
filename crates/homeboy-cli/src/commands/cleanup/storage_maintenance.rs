//! Per-attempt storage the daemon reclaims on its maintenance cadence (#18420).
//!
//! Every runner attempt leaves a path behind in one of these categories. Each
//! already has a cleanup implementation and a retention policy in
//! `homeboy cleanup`; this pass runs that same planner over exactly those
//! categories with `--apply` and default retention, inside the daemon's
//! bounded maintenance deadline. Nothing here widens a delete predicate: every
//! category keeps its own guards (live owner, active run, unpushed commits,
//! retention windows).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use homeboy::core::cleanup;
use homeboy::core::daemon::storage_maintenance::{
    register_storage_maintenance_provider, StorageMaintenanceOutcome, StorageMaintenanceProvider,
};
use serde_json::Value;

use super::{
    cleanup_category_metadata, is_bounded_continuation, run_cleanup_category,
    save_remote_workspace_cursors, CleanupArgs, CleanupCategoryArg, CleanupInventoryCategory,
    CleanupPassBudget, CleanupSweep,
};

/// The categories the daemon reclaims, in the order one pass visits them.
///
/// Scratch runs last: once admitted, a tree gets time to inspect and remove
/// entries even when synchronous setup runs past the category's cutoff.
///
/// Terminal runs carry each finished attempt's run directory and, once every
/// attempt is gone, its Cook directory (#20430).
///
/// Task worktrees are operator work: like automatic retention, the daemon
/// never reclaims them unattended.
pub(super) const DAEMON_MAINTENANCE_CATEGORIES: [CleanupCategoryArg; 5] = [
    CleanupCategoryArg::RuntimeTmp,
    CleanupCategoryArg::TerminalRuns,
    CleanupCategoryArg::GateInputs,
    CleanupCategoryArg::RemoteLabWorkspaces,
    CleanupCategoryArg::ControllerScratch,
];

/// Whether `category` (an inventory category name) is reclaimed by the daemon
/// maintenance pass, so `homeboy cleanup` must not tell operators to reclaim
/// it by hand.
pub(super) fn reclaimed_by_daemon(category: &str) -> bool {
    DAEMON_MAINTENANCE_CATEGORIES
        .iter()
        .any(|arg| cleanup_category_metadata(*arg).category == category)
}

thread_local! {
    static CATEGORIES_IN_PROCESS: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is running a daemon maintenance pass.
///
/// The pass budget is far below what a spawned category process needs to
/// start and be reaped, so the pass runs its categories in process; each one
/// stops at its own deadline instead of being killed with its lock held.
pub(super) fn categories_run_in_process() -> bool {
    CATEGORIES_IN_PROCESS.with(Cell::get)
}

struct InProcessCategories;

impl InProcessCategories {
    fn enter() -> Self {
        CATEGORIES_IN_PROCESS.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for InProcessCategories {
    fn drop(&mut self) {
        CATEGORIES_IN_PROCESS.with(|flag| flag.set(false));
    }
}

/// Register per-attempt reclamation with the daemon's maintenance pass.
pub(crate) fn register_storage_maintenance() {
    register_storage_maintenance_provider(Box::new(PerAttemptStorageMaintenance));
}

struct PerAttemptStorageMaintenance;

impl StorageMaintenanceProvider for PerAttemptStorageMaintenance {
    fn reclaim(&self, deadline: Instant) -> StorageMaintenanceOutcome {
        reclaim_per_attempt_storage(deadline)
    }
}

/// A cursor through retained inventory is not a reclamation backlog. An
/// incomplete tree must do more than its guaranteed first step to get a retry.
fn has_reclamation_backlog(row: &CleanupInventoryCategory) -> bool {
    if !is_bounded_continuation(row) {
        return false;
    }
    let trees = &row.output["dependency_trees"];
    if trees["paused_tree"].as_bool() == Some(true) {
        return row.applied_count > 0
            || trees["removed_count"].as_u64().unwrap_or_default() > 0
            || trees["reclaimed_inodes"].as_u64().unwrap_or_default() > 1
            || trees["inspected_inodes"].as_u64().unwrap_or_default() > 1;
    }
    row.applied_count > 0
        || row.reclaimed_bytes > 0
        || row.reclaimed_inodes.unwrap_or_default() > 0
        || trees["removed_count"].as_u64().unwrap_or_default() > 0
}

/// Run one bounded pass over [`DAEMON_MAINTENANCE_CATEGORIES`].
///
/// Each category gets an equal share of what remains of the pass, so one
/// category with a large backlog cannot starve the others; time a category
/// leaves unused flows to the ones after it. Each resumes from the cursor the
/// previous pass persisted for it. A category that fails is reported and the
/// pass moves on to the next one; health and continuation are independent.
fn reclaim_per_attempt_storage(deadline: Instant) -> StorageMaintenanceOutcome {
    let pass_deadline = SystemTime::now()
        .checked_add(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(SystemTime::now);
    let mut failures = Vec::new();
    let mut backlog = false;
    // The pass lease admits one pass at a time and holds the cursors; it is
    // released when this function returns, which the deadline bounds.
    let mut retention =
        match homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()
            .and_then(|store| {
                cleanup::begin_automatic_retention_pass(
                    store,
                    cleanup::AutomaticRetentionKind::DaemonStorage,
                    SystemTime::now(),
                )
            }) {
            Ok(Some(pass)) => Some(pass),
            Ok(None) => {
                return StorageMaintenanceOutcome {
                    backlog: false,
                    health: Ok(()),
                };
            }
            // Reclaiming is most urgent exactly when the store cannot be written;
            // the pass runs without resume cursors and reports why.
            Err(error) => {
                failures.push(format!("resume cursors unavailable: {}", error.message));
                None
            }
        };
    let mut cursors: BTreeMap<String, String> = retention
        .as_ref()
        .and_then(|pass| pass.cursor())
        .and_then(|cursor| serde_json::from_str(cursor).ok())
        .unwrap_or_default();

    let _in_process = InProcessCategories::enter();
    let mut categories: Vec<CleanupInventoryCategory> = Vec::new();
    for (index, category) in DAEMON_MAINTENANCE_CATEGORIES.into_iter().enumerate() {
        if Instant::now() >= deadline {
            break;
        }
        let name = cleanup_category_metadata(category).category;
        let remote = category == CleanupCategoryArg::RemoteLabWorkspaces;
        // Scratch checkpoints into its own index under the deletion lock.
        // Use the same cursor as the hourly workflow and manual apply, rather
        // than letting a daemon-local cursor replay or skip part of that walk.
        let scratch = category == CleanupCategoryArg::ControllerScratch;
        if scratch {
            cursors.remove(name);
        }
        let args = CleanupArgs {
            apply: true,
            include: vec![category],
            exclude: Vec::new(),
            include_untagged: false,
            older_than_days: None,
            runtime_tmp_managed_older_than_days: None,
            limit: None,
            full: false,
            cursor: if remote {
                retention.as_ref().map(|pass| {
                    serde_json::to_string(pass.remote_workspace_cursors()).expect("cursor map")
                })
            } else if scratch {
                None
            } else {
                cursors.get(name).cloned()
            },
            command: None,
        };
        let sweep = match CleanupSweep::new(&args) {
            Ok(sweep) => sweep,
            Err(error) => {
                failures.push(format!("{name}: {}", error.message));
                continue;
            }
        };
        let categories_left = (DAEMON_MAINTENANCE_CATEGORIES.len() - index) as u32;
        let share = pass_deadline
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO)
            / categories_left;
        // Scratch can finish an admitted tree with fresh inspection and removal
        // slices. Leave room for those inside its share of the daemon pass.
        let share = if scratch {
            share.saturating_sub(homeboy::agents::controller_scratch::TREE_WORK_HEADROOM)
        } else {
            share
        };
        let mut budget = CleanupPassBudget::until(SystemTime::now().checked_add(share));
        let first = categories.len();
        run_cleanup_category(&sweep, category, &mut budget, &mut categories);
        let rows = &categories[first..];
        backlog |= rows.iter().any(has_reclamation_backlog);
        for row in rows {
            if let Some(failure) = row
                .failure
                .as_ref()
                .filter(|_| !is_bounded_continuation(row))
            {
                failures.push(format!("{}: {}", row.category, failure.message));
            }
        }
        if remote {
            if let Some(pass) = retention.as_mut() {
                save_remote_workspace_cursors(pass, rows);
            }
        } else if let Some(row) = rows.iter().find(|row| {
            !scratch
                && row.failure.is_none()
                && row.outcome != super::CLEANUP_PHASE_OUTCOME_DEFERRED
        }) {
            // A completed walk clears the cursor so the next pass starts over;
            // a failed or deferred category keeps the position it had.
            match row.output.get("next_cursor").and_then(Value::as_str) {
                Some(next) => cursors.insert(name.to_string(), next.to_string()),
                None => cursors.remove(name),
            };
        }
    }

    if let Some(pass) = retention {
        let status = if failures.is_empty() {
            "completed"
        } else {
            "partial_failure"
        };
        let cursor =
            (!cursors.is_empty()).then(|| serde_json::to_string(&cursors).expect("cursor map"));
        if let Err(error) = pass.finish(status, cursor) {
            failures.push(format!("persist resume cursors: {}", error.message));
        }
    }
    StorageMaintenanceOutcome {
        backlog,
        health: if failures.is_empty() {
            Ok(())
        } else {
            Err(homeboy::core::Error::internal_unexpected(format!(
                "per-attempt storage maintenance: {}",
                failures.join("; ")
            )))
        },
    }
}

#[cfg(test)]
mod tests {

    use std::time::{Duration, Instant, SystemTime};

    use super::*;

    #[test]
    fn the_plan_covers_every_per_attempt_path() {
        for category in [
            CleanupCategoryArg::ControllerScratch,
            CleanupCategoryArg::RuntimeTmp,
            CleanupCategoryArg::TerminalRuns,
            CleanupCategoryArg::GateInputs,
            // Needs a connected runner to exercise end to end; its presence in
            // the plan is what puts `_lab_workspaces/*` on the cadence.
            CleanupCategoryArg::RemoteLabWorkspaces,
        ] {
            assert!(
                DAEMON_MAINTENANCE_CATEGORIES.contains(&category),
                "{category:?} is not reclaimed on the daemon cadence"
            );
            assert!(reclaimed_by_daemon(
                cleanup_category_metadata(category).category
            ));
        }
        assert_eq!(DAEMON_MAINTENANCE_CATEGORIES.len(), 5);
        assert!(!DAEMON_MAINTENANCE_CATEGORIES.contains(&CleanupCategoryArg::TaskWorktrees));
        assert!(!reclaimed_by_daemon("task_worktrees"));
    }

    #[test]
    fn the_registered_provider_reclaims_finished_attempts_and_keeps_active_ones() {
        homeboy::test_support::with_isolated_home(|root| {
            let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
            let running = store
                .start_run(homeboy::core::observation::NewRunRecordBuilder::new("test").build())
                .unwrap();

            // controller-scratch: an aged released lease whose owner exited, and one
            // still held by a running attempt.
            let released = homeboy::agents::controller_scratch::allocate_attempt_at(
                &homeboy::core::paths::homeboy_data().unwrap(),
                "finished",
                "plan",
                "task",
                1,
            )
            .unwrap();
            std::fs::write(released.path.join("output"), "done").unwrap();
            homeboy::agents::controller_scratch::release_aged_attempt_by_exited_owner_for_test(
                &released,
            )
            .unwrap();
            let active = homeboy::agents::controller_scratch::allocate_attempt_at(
                &homeboy::core::paths::homeboy_data().unwrap(),
                &running.id,
                "plan",
                "task",
                1,
            )
            .unwrap();
            std::fs::write(active.path.join("live"), "active").unwrap();

            // task-worktrees are operator work: a clean, unowned checkout an
            // operator just created survives the pass, as does an owned one.
            let source = root.path().join("repo");
            std::fs::create_dir_all(&source).unwrap();
            homeboy_test_support::git::GitFixture::with_identity(
                &source,
                "Test",
                "test@example.com",
            )
            .run(&["-c", "commit.gpgsign=false", "init", "-q", "-b", "main"]);
            std::fs::write(source.join("README"), "fixture\n").unwrap();
            homeboy_test_support::git::GitFixture::with_identity(
                &source,
                "Test",
                "test@example.com",
            )
            .run(&["-c", "commit.gpgsign=false", "add", "."]);
            homeboy_test_support::git::GitFixture::with_identity(
                &source,
                "Test",
                "test@example.com",
            )
            .run(&[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "initial",
            ]);
            let finished_worktree = root.path().join("finished-worktree");
            let active_worktree = root.path().join("active-worktree");
            for (id, path) in [
                ("fixture@finished", &finished_worktree),
                ("fixture@active", &active_worktree),
            ] {
                homeboy_test_support::git::GitFixture::with_identity(
                    &source,
                    "Test",
                    "test@example.com",
                )
                .run(&[
                    "-c",
                    "commit.gpgsign=false",
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("task/{id}"),
                    path.to_str().unwrap(),
                    "main",
                ]);
            }
            std::fs::write(active_worktree.join("work"), "in flight\n").unwrap();
            homeboy_test_support::git::GitFixture::with_identity(
                &active_worktree,
                "Test",
                "test@example.com",
            )
            .run(&["-c", "commit.gpgsign=false", "add", "."]);
            homeboy_test_support::git::GitFixture::with_identity(
                &active_worktree,
                "Test",
                "test@example.com",
            )
            .run(&[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "in flight",
            ]);
            homeboy::core::worktree::record_linked_active_for_test(
                "fixture@finished",
                &source,
                &finished_worktree,
                None,
            );
            homeboy::core::worktree::record_linked_active_for_test(
                "fixture@active",
                &source,
                &active_worktree,
                Some(&running.id),
            );

            // runtime-tmp: a stale ownerless root, and one a live owner holds.
            // The live owner needs a socket-safe root to land in this one.
            let runtime = tempfile::tempdir_in("/tmp").unwrap();
            let previous = std::env::var_os("HOMEBOY_RUNTIME_TMPDIR");
            std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", runtime.path());
            let stale_tmp = runtime.path().join("homeboy-stray-finished");
            std::fs::create_dir(&stale_tmp).unwrap();
            std::fs::write(stale_tmp.join("payload"), "stale").unwrap();
            std::fs::File::open(&stale_tmp)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(30 * 86_400))
                .unwrap();
            let live_tmp =
                homeboy::core::engine::temp::RuntimeTempOwner::allocate("live", "test").unwrap();
            std::fs::write(live_tmp.path().join("payload"), "live").unwrap();

            register_storage_maintenance();
            let result = homeboy::core::daemon::storage_maintenance::with_provider(|provider| {
                provider.reclaim(Instant::now() + Duration::from_secs(60))
            });

            match previous {
                Some(value) => std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", value),
                None => std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR"),
            }
            result.health.expect("maintenance pass");

            assert!(!released.path.exists(), "released scratch was kept");
            assert!(
                active.path.join("live").exists(),
                "active scratch was reclaimed"
            );
            assert!(
                finished_worktree.exists(),
                "an operator's task worktree was reclaimed unattended"
            );
            assert!(
                active_worktree.join("work").exists(),
                "active task worktree was reclaimed"
            );
            assert!(!stale_tmp.exists(), "stale runtime temp root was kept");
            assert!(
                live_tmp.path().join("payload").exists(),
                "live runtime temp root was reclaimed"
            );
        });
    }

    #[test]
    fn runtime_cursor_only_requests_a_short_retry_after_reclaiming() {
        use homeboy::core::test_support::EnvVarGuard;

        homeboy::test_support::with_isolated_home(|_| {
            let runtime = tempfile::tempdir_in("/tmp").unwrap();
            let _runtime = EnvVarGuard::set("HOMEBOY_RUNTIME_TMPDIR", runtime.path());
            let limit = cleanup::resolve_cleanup_policy(Default::default())
                .unwrap()
                .scan_limit();
            let entries: Vec<_> = (0..=limit)
                .map(|index| {
                    let path = runtime.path().join(format!("homeboy-stray-{index:08}"));
                    std::fs::create_dir(&path).unwrap();
                    path
                })
                .collect();
            let read_cursor = || {
                let store =
                    homeboy::core::observation::ObservationStore::open_initialized().unwrap();
                let pass = cleanup::begin_automatic_retention_pass(
                    store,
                    cleanup::AutomaticRetentionKind::DaemonStorage,
                    SystemTime::now(),
                )
                .unwrap()
                .unwrap();
                let cursors: BTreeMap<String, String> =
                    serde_json::from_str(pass.cursor().expect("saved cursor map")).unwrap();
                let cursor = cursors["runtime_tmp"].clone();
                pass.finish("completed", Some(serde_json::to_string(&cursors).unwrap()))
                    .unwrap();
                cursor
            };

            register_storage_maintenance();
            let reclaim = |budget| {
                homeboy::core::daemon::storage_maintenance::with_provider(|provider| {
                    provider.reclaim(Instant::now() + budget)
                })
            };

            // The runtime share is smaller than its reporting headroom:
            // a bounded inventory with no removals saves the start of the walk.
            let idle = reclaim(Duration::from_secs(4));
            idle.health.unwrap();
            assert!(!idle.backlog);
            let idle_cursor = read_cursor();
            assert!(entries.iter().all(|path| path.exists()));

            for path in &entries {
                age_directory(path);
            }
            let productive = reclaim(Duration::from_secs(60));
            productive.health.unwrap();
            assert!(productive.backlog);
            assert_ne!(read_cursor(), idle_cursor);
            assert!(!entries[0].exists());
            assert!(entries[limit].exists(), "next page must still have work");
        });
    }

    #[test]
    fn paused_tree_needs_more_than_token_progress_for_a_short_retry() {
        use super::super::{category_from_output, CleanupCategoryMetrics};

        let row = |inspected, removed| {
            let mut row = category_from_output(
                cleanup_category_metadata(CleanupCategoryArg::ControllerScratch),
                true,
                CleanupCategoryMetrics {
                    candidate_count: 0,
                    applied_count: 0,
                    skipped_count: 0,
                    estimated_bytes: 0,
                    reclaimed_bytes: removed,
                },
                serde_json::json!({"dependency_trees": {
                    "paused_tree": true,
                    "inspected_inodes": inspected,
                    "reclaimed_inodes": removed,
                }}),
            )
            .unwrap();
            row.inventory_completeness = "partial".into();
            row
        };
        assert!(!has_reclamation_backlog(&row(1, 0)));
        assert!(!has_reclamation_backlog(&row(0, 1)));
        assert!(has_reclamation_backlog(&row(2, 0)));
        assert!(has_reclamation_backlog(&row(0, 2)));
    }

    /// Persist a Cook recipe declaring one attempt, as Cook admission does.
    fn persist_cook(cook_id: &str, attempt_run_id: &str) {
        use homeboy::agents::agent_task_service as service;
        let plan = homeboy::agents::agent_task_scheduler::AgentTaskPlan::new(
            "retention-cook-plan",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "provider",
                "executor": { "backend": "fixture", "model": "fixture-model" },
                "instructions": "retention fixture"
            }))
            .unwrap()],
        );
        service::persist_initial_recipe(&service::CookRequest {
            identity: service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: attempt_run_id.to_string(),
                initial_plan: plan,
            },
            workspace: service::CookWorkspace {
                to_worktree: "fixture@retention".to_string(),
                source_worktree_path: None,
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: service::CookRetryPolicy { max_attempts: 1 },
            finalization: service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Retention Cook".to_string(),
                commit_message: "Retention Cook".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context:
                homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                    .unwrap(),
        })
        .unwrap();
    }

    #[test]
    fn gate_inputs_cleanup_expires_idle_inputs_and_continues_past_failure() {
        use homeboy::agents::agent_task_gate::data_inputs::{self, GateInput};
        use std::fs;

        homeboy::test_support::with_isolated_home(|home| {
            let root = data_inputs::store_root().unwrap();
            let source = home.path().join("source");
            fs::create_dir(&source).unwrap();
            let mut leases = Vec::new();
            let mut cases = Vec::new();
            for (name, kept) in [
                ("recently reused", true),
                ("shared lease", true),
                ("interrupted copy", false),
                ("unreadable stamp", true),
                ("expired fixture", false),
                ("broken lock", true),
                ("expired after broken lock", false),
            ] {
                let (store, input, path) = if name == "expired fixture" {
                    fs::write(source.join("file"), name).unwrap();
                    let (digest, size_bytes, directory) = data_inputs::inspect(&source).unwrap();
                    let input = GateInput {
                        id: name.into(),
                        source: String::new(),
                        env: "DATA".into(),
                        digest,
                        size_bytes,
                        directory,
                    };
                    let store = root.join("provider-fixtures");
                    input.materialize(&source, &store).unwrap();
                    let path = input.path_in(&store).unwrap();
                    (store, input, path)
                } else {
                    // Fixed names put the failing item first in the files bucket.
                    let hex = if name == "broken lock" {
                        "0".repeat(64)
                    } else {
                        format!("{:064x}", cases.len() + 1)
                    };
                    let input = GateInput {
                        id: name.into(),
                        source: String::new(),
                        env: "DATA".into(),
                        digest: format!("sha256:{hex}"),
                        size_bytes: 0,
                        directory: false,
                    };
                    let path = input.path_in(&root).unwrap();
                    (root.clone(), input, path)
                };
                let parent = path.parent().unwrap();
                fs::create_dir_all(parent).unwrap();
                let probe = if name == "interrupted copy" {
                    let stage = parent.join(".staging-interrupted");
                    fs::create_dir(&stage).unwrap();
                    fs::write(stage.join("partial"), "partial").unwrap();
                    stage
                } else {
                    if !path.exists() {
                        fs::write(&path, "").unwrap();
                    }
                    let stamp = parent.join("input.complete");
                    if name == "unreadable stamp" {
                        fs::create_dir(stamp).unwrap();
                        age_directory(&path);
                    } else {
                        fs::write(&stamp, "").unwrap();
                        age_directory(&stamp);
                    }
                    path.clone()
                };
                match name {
                    "recently reused" | "shared lease" => {
                        // These fixtures need a real digest for the open/materialize path.
                        fs::write(source.join("file"), name).unwrap();
                        let (digest, size_bytes, directory) =
                            data_inputs::inspect(&source).unwrap();
                        let input = GateInput {
                            digest,
                            size_bytes,
                            directory,
                            ..input
                        };
                        input.materialize(&source, &store).unwrap();
                        let (verified, lease) = input.open(&store).unwrap();
                        let stamp = verified.with_file_name("input.complete");
                        age_directory(&stamp);
                        if name == "shared lease" {
                            leases.push(lease);
                        } else {
                            drop(lease);
                            assert!(input.materialize(&source, &store).unwrap());
                        }
                        fs::remove_dir_all(parent).unwrap();
                        cases.push((name, verified, kept));
                        continue;
                    }
                    "broken lock" => {
                        fs::create_dir_all(
                            parent
                                .parent()
                                .unwrap()
                                .join(".locks")
                                .join(parent.file_name().unwrap()),
                        )
                        .unwrap();
                    }
                    _ => {}
                }
                cases.push((name, probe, kept));
            }

            let cleanup = |apply| {
                super::super::run(
                    CleanupArgs {
                        apply,
                        include: vec![CleanupCategoryArg::GateInputs],
                        exclude: Vec::new(),
                        include_untagged: false,
                        older_than_days: Some(0),
                        runtime_tmp_managed_older_than_days: None,
                        limit: None,
                        full: true,
                        cursor: None,
                        command: None,
                    },
                    homeboy::cli_surface::Placement::Local,
                )
                .unwrap()
                .0
            };
            let dry = cleanup(false);
            assert_eq!(dry["categories"][0]["candidate_count"], 3, "{dry}");
            assert!(cases.iter().all(|(_, path, _)| path.exists()));
            let applied = cleanup(true);
            let row = &applied["categories"][0];
            assert_eq!(row["applied_count"], 3, "{applied}");
            assert_eq!(row["output"]["failures"].as_array().unwrap().len(), 1);
            for (name, path, kept) in cases {
                assert_eq!(path.exists(), kept, "{name}");
                if kept && path.is_dir() {
                    assert!(std::process::Command::new("chmod")
                        .args(["-R", "u+w"])
                        .arg(path)
                        .status()
                        .unwrap()
                        .success());
                }
            }
            drop(leases);
        });
    }

    fn age_directory(path: &std::path::Path) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60 * 86_400))
            .unwrap();
    }

    /// Terminal-run retention releases the file-backed state of the runs it
    /// deletes, of runs whose rows are already gone, and of Cooks whose
    /// attempts are all gone (#20430). Live, recent and unsettled state stays,
    /// and a spent budget stops after one removal with a saved cursor.
    #[test]
    fn terminal_run_retention_prunes_released_run_and_cook_directories() {
        use fs4::fs_std::FileExt;
        use homeboy::core::observation::runs_service;

        homeboy::test_support::with_isolated_home(|_| {
            homeboy::agents::agent_task_service::register_cook_retention();
            let data = homeboy::core::paths::homeboy_data().unwrap();
            let runs = data.join("agent-task-runs");
            let cooks = data.join("agent-task-cooks");
            let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
            let new_run = || {
                store
                    .start_run(
                        homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build(),
                    )
                    .unwrap()
            };
            let expired = new_run();
            let recent = new_run();
            let live = new_run();
            for run in [&expired, &recent] {
                store
                    .finish_run(&run.id, homeboy::core::observation::RunStatus::Pass, None)
                    .unwrap();
            }
            let db = rusqlite::Connection::open(store.status().unwrap().path).unwrap();
            db.execute(
                "UPDATE runs SET finished_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
                [&expired.id],
            )
            .unwrap();
            drop(db);

            persist_cook("cook-settled", "cook-settled-attempt-1");
            persist_cook("cook-unsettled", &live.id);
            persist_cook("cook-recent", "cook-recent-attempt-1");
            persist_cook("cook-driven", "cook-driven-attempt-1");
            let driver = std::fs::File::create(cooks.join("cook-driven/driver.lock")).unwrap();
            driver.lock_exclusive().unwrap();

            for name in [
                expired.id.as_str(),
                recent.id.as_str(),
                live.id.as_str(),
                "orphan-old",
                "orphan-recent",
            ] {
                std::fs::create_dir_all(runs.join(name)).unwrap();
                std::fs::write(runs.join(name).join("plan.json"), "{}").unwrap();
            }
            for name in [
                expired.id.as_str(),
                recent.id.as_str(),
                live.id.as_str(),
                "orphan-old",
            ] {
                age_directory(&runs.join(name));
            }
            for name in ["cook-settled", "cook-unsettled", "cook-driven"] {
                age_directory(&cooks.join(name));
            }

            let spent_pass = |cursor| {
                runs_service::retain_terminal_runs(
                    runs_service::TerminalRunRetentionOptions {
                        apply: true,
                        age_policy: homeboy::core::observation::TerminalRunAgePolicy::configured(
                            30,
                        ),
                        limit: 1000,
                        cursor,
                        deadline: Some(SystemTime::now()),
                    },
                    |_| {},
                )
                .unwrap()
            };
            // The first spent pass deletes the expired run, then stops.
            let first = spent_pass(None);
            assert_eq!(first.removed_run_count, 1);
            assert_eq!(first.file_state.removed_directory_count, 0);
            assert!(!runs.join(&expired.id).exists());
            // The resumed spent pass removes one released directory, then stops.
            let second = spent_pass(Some(first.next_cursor.expect("saved cursor")));
            assert_eq!(second.removed_run_count, 0);
            assert_eq!(second.file_state.removed_directory_count, 1);
            assert!(second.next_cursor.is_some(), "spent pass saved no cursor");
            assert!(!runs.join("orphan-old").exists());
            assert!(cooks.join("cook-settled").exists());

            // The daemon pass drains the rest.
            register_storage_maintenance();
            homeboy::core::daemon::storage_maintenance::with_provider(|provider| {
                provider.reclaim(Instant::now() + Duration::from_secs(60))
            })
            .health
            .expect("maintenance pass");

            assert!(!cooks.join("cook-settled").exists(), "settled Cook kept");
            for kept in [&recent.id, &live.id, &"orphan-recent".to_string()] {
                assert!(runs.join(kept).exists(), "run directory {kept} removed");
            }
            for kept in ["cook-unsettled", "cook-recent", "cook-driven"] {
                assert!(cooks.join(kept).exists(), "Cook directory {kept} removed");
            }
            drop(driver);
        });
    }

    /// The daemon pass reclaims workspaces another controller dispatched, in a
    /// root only this host's own job records name. Only a workspace whose job
    /// settled in this host's ledger past the retention age goes; every other
    /// one stays, and the inventory says why.
    #[test]
    fn retention_reclaims_other_controllers_finished_lab_workspaces() {
        use homeboy::core::api_jobs::{JobStatus, JobStore};

        struct Case {
            name: &'static str,
            /// `None`: the state file names a job this host never ran.
            job: Option<JobStatus>,
            settled_hours_ago: u64,
            policy: &'static str,
            readable_state: bool,
            /// `None`: reclaimed. Otherwise part of the reported reason.
            kept_for: Option<&'static str>,
        }
        let case = |name, job, settled_hours_ago, kept_for| Case {
            name,
            job,
            settled_hours_ago,
            policy: "delete_on_success",
            readable_state: true,
            kept_for,
        };
        let cases = [
            case("failed-old", Some(JobStatus::Failed), 48, None),
            case("succeeded-old", Some(JobStatus::Succeeded), 48, None),
            case(
                "active",
                Some(JobStatus::Running),
                48,
                Some("active_runner_job"),
            ),
            case(
                "recent",
                Some(JobStatus::Failed),
                1,
                Some("younger_than_min_age"),
            ),
            case("unknown-job", None, 48, Some("runner_job_unknown")),
            Case {
                policy: "delete_after_ttl",
                ..case(
                    "ttl-running",
                    Some(JobStatus::Failed),
                    48,
                    Some("resource_ttl_unexpired"),
                )
            },
            Case {
                policy: "preserve",
                ..case(
                    "preserved",
                    Some(JobStatus::Failed),
                    48,
                    Some("resource_cleanup_policy_preserve"),
                )
            },
            Case {
                policy: "manual",
                ..case(
                    "manual-cleanup",
                    Some(JobStatus::Failed),
                    48,
                    Some("resource_cleanup_policy_manual"),
                )
            },
            Case {
                policy: "unrecognized",
                ..case(
                    "invalid-policy",
                    Some(JobStatus::Failed),
                    48,
                    Some("resource_cleanup_policy_invalid"),
                )
            },
            Case {
                readable_state: false,
                ..case(
                    "unreadable-state",
                    Some(JobStatus::Failed),
                    48,
                    Some("workspace_metadata_invalid"),
                )
            },
        ];

        homeboy::test_support::with_isolated_home(|home| {
            let workspace_of = |case: &Case| {
                let root = match case.job {
                    Some(_) => "other-controller",
                    None => "third-controller",
                };
                home.path()
                    .join(root)
                    .join("_lab_workspaces")
                    .join(case.name)
            };
            // The dispatching controller's source path happens to exist here.
            let source = home.path().join("source");
            std::fs::create_dir_all(&source).unwrap();
            let database = homeboy::core::paths::observation_db().unwrap();
            homeboy::core::observation::ObservationStore::open_initialized().unwrap();
            let jobs = JobStore::open_without_reconciliation(&database).unwrap();
            let now_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;

            for case in &cases {
                let workspace = workspace_of(case);
                let state = workspace.with_file_name(format!("{}-homeboy-state", case.name));
                std::fs::create_dir_all(&workspace).unwrap();
                std::fs::write(workspace.join("file.txt"), "work\n").unwrap();
                std::fs::create_dir_all(&state).unwrap();
                let run_id = format!("run-{}", case.name);
                let job_id = match case.job {
                    None => "00000000-0000-4000-8000-000000000000".to_string(),
                    Some(status) => {
                        let id = jobs
                            .create_local_run_in(&run_id, &workspace, status)
                            .unwrap()
                            .id;
                        if status.is_terminal() {
                            let settled = now_ms - case.settled_hours_ago * 3_600_000;
                            rusqlite::Connection::open(&database)
                                .unwrap()
                                .execute(
                                    "UPDATE daemon_jobs SET body =
                                     json_set(body, '$.job.finished_at_ms', ?1) WHERE job_id = ?2",
                                    rusqlite::params![settled as i64, id.to_string()],
                                )
                                .unwrap();
                        }
                        id.to_string()
                    }
                };
                let metadata = serde_json::json!({
                    "schema": "homeboy/runner-workspace/v1",
                    "runner_id": "their-name-for-this-host",
                    "run_id": run_id,
                    "job_id": job_id,
                    "local_path": source,
                    "remote_path": workspace,
                    "resource_lifecycle": {
                        "run_id": run_id,
                        "status": "failed",
                        "cleanup_policy": case.policy,
                        "ttl": "P30D",
                    },
                });
                std::fs::write(
                    state.join("runner-workspace.json"),
                    if case.readable_state {
                        metadata.to_string()
                    } else {
                        "{".to_string()
                    },
                )
                .unwrap();
                age_directory(&workspace);
                age_directory(&state);
            }

            // This one is in a root no job here names; the materialization
            // registry knows it.
            homeboy::runner::record_lab_workspace(
                &workspace_of(cases.iter().find(|case| case.job.is_none()).unwrap())
                    .display()
                    .to_string(),
            );

            let policy = cleanup::resolve_cleanup_policy(Default::default()).unwrap();
            let inventory: Vec<_> =
                super::super::remote_lab_workspace_categories(policy, false, None, None)
                    .unwrap()
                    .into_iter()
                    .filter(|category| !category.skipped)
                    .collect();
            assert_eq!(inventory.len(), 2, "both roots are listed");
            assert!(inventory
                .iter()
                .any(|root| root.estimated_inodes.is_some_and(|inodes| inodes > 0)));
            let listed = inventory
                .iter()
                .map(|root| root.output["candidates"].to_string())
                .collect::<String>();
            let report = inventory
                .iter()
                .map(|root| root.output.to_string())
                .collect::<String>();
            for case in &cases {
                assert_eq!(
                    listed.contains(&format!("/{}\"", case.name)),
                    case.kept_for.is_none(),
                    "{}: {report}",
                    case.name
                );
                if let Some(reason) = case.kept_for {
                    assert!(report.contains(reason), "{}: {report}", case.name);
                }
                assert!(workspace_of(case).exists(), "a dry run deletes");
            }

            register_storage_maintenance();
            homeboy::core::daemon::storage_maintenance::with_provider(|provider| {
                provider.reclaim(Instant::now() + Duration::from_secs(60))
            })
            .health
            .expect("maintenance pass");
            for case in &cases {
                assert_eq!(
                    workspace_of(case).exists(),
                    case.kept_for.is_some(),
                    "{}",
                    case.name
                );
            }
        });
    }
}
