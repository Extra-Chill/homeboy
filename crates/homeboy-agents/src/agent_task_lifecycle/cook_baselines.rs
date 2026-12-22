//! Durable ownership of baseline checkouts handed off to another process.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use homeboy_core::worktree::cook_baselines::{
    inspect_cook_baseline, is_cook_baseline, COOK_BASELINE_DIR,
};
use homeboy_core::{Error, Result};

use super::AgentTaskLifecycleStore;

/// Read the controller-owned plans, not runner transport plans (whose roots
/// may have been rewritten). A live Cook also protects its completed attempt's
/// baseline while deciding whether to continue.
pub fn live_cook_baseline_paths(store: &AgentTaskLifecycleStore) -> Result<HashSet<PathBuf>> {
    if !store
        .observation_db_path()
        .try_exists()
        .map_err(|error| Error::internal_io(error.to_string(), None))?
    {
        return Ok(HashSet::new());
    }
    let (records, health) = store.read_active_records()?;
    if health.malformed > 0 {
        return Err(Error::internal_unexpected(
            "cannot prove Cook baseline ownership: unreadable active run records",
        ));
    }
    let mut runs = BTreeSet::new();
    let supervisor = super::run_owner::SupervisorJobs::read_in_store(store);
    let now = chrono::Utc::now();
    for record in records {
        // A stale remote owner cannot be disproved from the controller. Keep
        // queued runs, too: their staging worker may not have started yet.
        if record.state() != homeboy_lifecycle_contract::RunExecutionState::Queued
            && record.runner_job_id().is_none()
            && super::cook_run_state::classify_liveness(&record, now, &supervisor)
                == crate::agent_task_service::AgentTaskLiveness::Stale
        {
            continue;
        }
        let cook_id = record.metadata["cook_id"]
            .as_str()
            .unwrap_or(&record.run_id);
        if let Some(index) = super::lifecycle_store::projected_cook_index_in_store(store, cook_id)?
        {
            runs.extend(index.attempts.into_iter().map(|entry| entry.run_id));
        }
        runs.insert(record.run_id);
    }
    let mut paths = HashSet::new();
    for run in runs {
        paths.extend(plan_workspaces(store, &run)?);
    }
    // Gate and verification observations can also name a checkout or a
    // subdirectory as their cwd without having an agent-task plan.
    paths.extend(
        store
            .open_observation_readonly()?
            .list_active_runs()?
            .into_iter()
            .filter(|run| {
                run.kind != "agent-task"
                    && homeboy_core::observation::runs_service::stale_running_reason(
                        run,
                        &homeboy_engine_primitives::command::process_is_running,
                    )
                    .is_none()
            })
            .filter_map(|run| run.cwd)
            .filter_map(|cwd| PathBuf::from(cwd).canonicalize().ok()),
    );
    Ok(paths)
}

/// Runs and checkouts a live Cook can still act on.
pub(crate) struct LiveCookUse {
    pub(crate) runs: HashSet<String>,
    pub(crate) paths: HashSet<PathBuf>,
}

/// Every attempt of a Cook that is running, promoting, or has a continuation
/// waiting, plus each checkout a live Cook, gate or verification run names. An
/// attempt can be terminal while its Cook still decides what to do with it.
pub(crate) fn live_cook_use(store: &AgentTaskLifecycleStore) -> Result<LiveCookUse> {
    let mut used = LiveCookUse {
        runs: HashSet::new(),
        paths: live_cook_baseline_paths(store)?,
    };
    if !store
        .observation_db_path()
        .try_exists()
        .map_err(|error| Error::internal_io(error.to_string(), None))?
    {
        return Ok(used);
    }
    for record in store.read_live_cook_candidates()? {
        let cook_id = record.metadata["cook_id"]
            .as_str()
            .unwrap_or(&record.run_id);
        if let Some(index) = super::lifecycle_store::projected_cook_index_in_store(store, cook_id)?
        {
            used.runs
                .extend(index.attempts.into_iter().map(|entry| entry.run_id));
        }
        used.runs.insert(record.run_id);
    }
    for run in &used.runs {
        used.paths.extend(plan_workspaces(store, run)?);
    }
    Ok(used)
}

fn plan_workspaces(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<Vec<PathBuf>> {
    let plan_path = store.controller_plan_path(run_id);
    if !plan_path.try_exists().map_err(|error| {
        Error::internal_io(error.to_string(), Some(plan_path.display().to_string()))
    })? {
        return Ok(Vec::new());
    }
    Ok(store
        .read_controller_plan(run_id)?
        .tasks
        .into_iter()
        .filter_map(|task| task.workspace.root)
        .map(PathBuf::from)
        .filter_map(|path| path.canonicalize().ok())
        .collect())
}

/// Local guards release synchronous checkouts. Detached handoffs survive their
/// guards, so release the baselines bound to the terminal Cook's durable plans.
/// A failure leaves the checkout for the orphan sweep, not a failed Cook.
pub(super) fn release_terminal_baselines(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) {
    if let Err(error) = release(store, cook_id, run_id) {
        homeboy_core::log_status!("cook", "baseline release deferred: {}", error);
    }
}

fn release(store: &AgentTaskLifecycleStore, cook_id: &str, run_id: &str) -> Result<()> {
    let Ok(root) = store.artifact_root().join(COOK_BASELINE_DIR).canonicalize() else {
        return Ok(());
    };
    if !store.read_record(run_id)?.state().is_terminal()
        || (cook_id != run_id
            && store.record_exists(cook_id)?
            && !store.read_record(cook_id)?.state().is_terminal())
    {
        return Ok(());
    }
    let mut runs = vec![run_id.to_owned()];
    if let Some(index) = super::lifecycle_store::projected_cook_index_in_store(store, cook_id)? {
        if index.latest_run_id != run_id {
            return Ok(());
        }
        runs.extend(index.attempts.into_iter().map(|entry| entry.run_id));
    }
    let mut paths = BTreeSet::new();
    for run in runs {
        paths.extend(
            plan_workspaces(store, &run)?
                .into_iter()
                .filter(|path| is_cook_baseline(&root, path)),
        );
    }
    if paths.is_empty() {
        return Ok(());
    }
    let owned = live_cook_baseline_paths(store)?;
    let deadline = Some(Instant::now() + Duration::from_secs(5));
    for path in paths
        .iter()
        .filter(|path| !owned.iter().any(|workspace| workspace.starts_with(path)))
    {
        if let Ok(Ok(baseline)) = inspect_cook_baseline(path, None, deadline) {
            if let Err(error) = baseline.remove(deadline) {
                homeboy_core::log_status!("cook", "baseline release deferred: {}", error);
            }
        }
    }
    Ok(())
}
