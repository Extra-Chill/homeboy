//! Durable ownership of baseline checkouts handed off to another process.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use homeboy_core::observation::{ObservationStore, RunRecord};
use homeboy_core::worktree::cook_baselines::{
    inspect_cook_baseline, is_cook_baseline, COOK_BASELINE_DIR,
};
use homeboy_core::{Error, Result};

use super::AgentTaskLifecycleStore;

/// Read the controller-owned plans, not runner transport plans (whose roots
/// may have been rewritten). A live Cook also protects its completed attempt's
/// baseline while deciding whether to continue.
pub fn live_cook_baseline_paths(store: &AgentTaskLifecycleStore) -> Result<HashSet<PathBuf>> {
    let Some(observation) = open_observations(store)? else {
        return Ok(HashSet::new());
    };
    let active = observation.list_active_runs()?;
    let mut paths: HashSet<_> = gate_paths(&active).collect::<Result<_>>()?;
    for run in baseline_attempts(store, &observation, active)? {
        paths.extend(plan_workspaces(store, &run)?);
    }
    Ok(paths)
}

fn baseline_attempts(
    store: &AgentTaskLifecycleStore,
    observation: &ObservationStore,
    active: Vec<RunRecord>,
) -> Result<HashSet<String>> {
    let (records, health) =
        AgentTaskLifecycleStore::active_records_from_observations(observation, active)?;
    if health.malformed > 0 {
        return Err(Error::internal_unexpected(
            "cannot prove Cook baseline ownership: unreadable active run records",
        ));
    }
    let mut cooks = HashSet::new();
    let mut runs = HashSet::new();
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
        cooks.insert(record.cook_id().unwrap_or(&record.run_id).to_owned());
        runs.insert(record.run_id);
    }
    extend_attempts(observation, cooks, &mut runs)?;
    Ok(runs)
}

fn open_observations(store: &AgentTaskLifecycleStore) -> Result<Option<ObservationStore>> {
    if store.observation_db_path().try_exists()? {
        store.open_observation_readonly().map(Some)
    } else {
        Ok(None)
    }
}

fn gate_paths(active: &[RunRecord]) -> impl Iterator<Item = Result<PathBuf>> + '_ {
    active
        .iter()
        .filter(|run| {
            run.kind != "agent-task"
                && homeboy_core::observation::runs_service::stale_running_reason(
                    run,
                    &homeboy_engine_primitives::command::process_is_running,
                )
                .is_none()
        })
        .filter_map(|run| resolve_workspace(Path::new(run.cwd.as_deref()?)))
}

fn resolve_workspace(path: &Path) -> Option<Result<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Some(Ok(path)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(Err(error.into())),
    }
}

fn extend_attempts(
    observation: &ObservationStore,
    cooks: HashSet<String>,
    runs: &mut HashSet<String>,
) -> Result<()> {
    for cook in cooks {
        if let Some(index) =
            super::lifecycle_store::cook_index_from_observations(observation, &cook)?
        {
            runs.extend(index.attempts.into_iter().map(|entry| entry.run_id));
        }
    }
    Ok(())
}

/// Runs and checkouts a live Cook can still act on.
pub(crate) struct LiveCookUse {
    pub(crate) runs: HashSet<String>,
    pub(crate) paths: HashSet<PathBuf>,
}

/// Every attempt of a Cook that is running, promoting, or has a continuation
/// waiting, plus each checkout a live Cook, gate or verification run names. An
/// attempt can be terminal while its Cook still decides what to do with it.
pub(crate) fn live_cook_use(
    store: &AgentTaskLifecycleStore,
    plans: &mut LiveCookPlans,
) -> Result<LiveCookUse> {
    let mut used = LiveCookUse {
        runs: HashSet::new(),
        paths: HashSet::new(),
    };
    if let Some(observation) = open_observations(store)? {
        let active = observation.list_active_runs()?;
        for path in gate_paths(&active) {
            used.paths.insert(path?);
        }
        visit_live_attempts(&observation, active, |run| {
            used.runs.insert(run.to_owned());
            for path in plans.workspaces(store, run)? {
                used.paths.insert(path?);
            }
            Ok(false)
        })?;
    }
    Ok(used)
}

/// Visit the live evidence without building a global workspace map at the
/// deletion boundary. Any Cook can name any workspace, so we cannot filter
/// the candidates by the lease's run ID alone.
fn visit_live_attempts(
    observation: &ObservationStore,
    mut active: Vec<RunRecord>,
    mut visit: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    use super::lifecycle_store::{live_cook_candidate_filter, records_with_health};
    // Scratch retains running candidates even when their owners look stale.
    // Include active records outside the capped orchestration query, too.
    active.retain(|run| run.kind == "agent-task");
    active.extend(
        observation
            .list_agent_task_orchestration_candidates(&live_cook_candidate_filter(), 1000)?,
    );
    let mut seen = HashSet::new();
    active.retain(|run| seen.insert(run.id.clone()));
    let (records, health) = records_with_health(observation, active)?;
    if health.malformed > 0 {
        return Err(Error::internal_unexpected("unreadable live Cook records"));
    }
    let mut cooks = HashSet::new();
    let mut visited = HashSet::new();
    for record in records {
        let cook = record.cook_id().unwrap_or(&record.run_id);
        if cooks.insert(cook.to_owned()) {
            if let Some(index) =
                super::lifecycle_store::cook_index_from_observations(observation, cook)?
            {
                for attempt in index.attempts {
                    if visited.insert(attempt.run_id.clone()) && visit(&attempt.run_id)? {
                        return Ok(());
                    }
                }
            }
        }
        if visited.insert(record.run_id.clone()) && visit(&record.run_id)? {
            return Ok(());
        }
    }
    Ok(())
}

/// Per-pass decode cache, not an ownership snapshot. A different Cook can
/// name this lease in its plan. Compare the current bytes (including on a
/// recheck) and resolve roots again in case a symlink moved.
#[derive(Default)]
pub(crate) struct LiveCookPlans(HashMap<String, CachedPlan>);

struct CachedPlan {
    bytes: Vec<u8>,
    roots: Vec<PathBuf>,
}

impl LiveCookPlans {
    pub(crate) fn block_reason(
        &mut self,
        store: &AgentTaskLifecycleStore,
        run_id: &str,
        lease: &Path,
    ) -> Result<Option<&'static str>> {
        let Some(observation) = open_observations(store)? else {
            return Ok(None);
        };
        let active = observation.list_active_runs()?;
        for path in gate_paths(&active) {
            if path?.starts_with(lease) {
                return Ok(Some("a live Cook or gate uses this workspace"));
            }
        }
        let mut reason = None;
        visit_live_attempts(&observation, active, |run| {
            if run == run_id {
                reason = Some("a live Cook can still continue or retry from this workspace");
            } else {
                for path in self.workspaces(store, run)? {
                    if path?.starts_with(lease) {
                        reason = Some("a live Cook or gate uses this workspace");
                        break;
                    }
                }
            }
            Ok(reason.is_some())
        })?;
        Ok(reason)
    }

    fn workspaces(
        &mut self,
        store: &AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<impl Iterator<Item = Result<PathBuf>> + '_> {
        let path = store.controller_plan_path(run_id);
        let roots = match std::fs::read(&path) {
            Ok(bytes) => {
                if !self
                    .0
                    .get(run_id)
                    .is_some_and(|cached| cached.bytes == bytes)
                {
                    let plan =
                        AgentTaskLifecycleStore::decode_controller_plan(run_id, &path, &bytes)?;
                    self.0.insert(
                        run_id.to_owned(),
                        CachedPlan {
                            bytes,
                            roots: plan
                                .tasks
                                .into_iter()
                                .filter_map(|task| task.workspace.root.map(PathBuf::from))
                                .collect(),
                        },
                    );
                }
                self.0[run_id].roots.as_slice()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => &[],
            Err(error) => return Err(error.into()),
        };
        Ok(roots.iter().filter_map(|path| resolve_workspace(path)))
    }
}

fn plan_workspaces(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<Vec<PathBuf>> {
    let plan_path = store.controller_plan_path(run_id);
    if !plan_path.try_exists().map_err(|error| {
        Error::internal_io(error.to_string(), Some(plan_path.display().to_string()))
    })? {
        return Ok(Vec::new());
    }
    store
        .read_controller_plan(run_id)?
        .tasks
        .into_iter()
        .filter_map(|task| resolve_workspace(Path::new(task.workspace.root.as_deref()?)))
        .collect()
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
