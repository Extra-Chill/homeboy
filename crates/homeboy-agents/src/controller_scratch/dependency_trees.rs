//! Early reclamation inside retained attempt workspaces.
//!
//! The recovery window keeps recoverable code. Dependency and build trees are
//! not code: they go as soon as nothing can use the workspace, while source,
//! `.git`, untracked work and recovery evidence stay for the whole window.
//!
//! Every dispatch, retry and Cook continuation prepares its own checkout, so a
//! finished attempt's trees are never a later attempt's input. A Cook that is
//! still live can nonetheless promote from, gate or continue this workspace.
//! Recovery steps and gate claims can keep using a terminal attempt without
//! reopening its run, so they also retain it.
//!
//! When the scratch volume is below its configured reserve, the same proof
//! shortens the recovery window of released workspaces with no trees left.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use homeboy_core::capacity::{preflight_capacity, CapacityReserve, CapacityStatus};
use homeboy_core::cleanup::{
    checkout_trees, inspect_checkout_tree, remove_checkout_tree, CheckoutTreeInspection,
};
use homeboy_core::observation::ObservationStore;
use homeboy_core::output::OutputBudget;
use homeboy_core::Result;
use serde::{Deserialize, Serialize};

use super::{
    cleanup_lifecycle_block_reason, git_safety_path, read_index_at_unlocked, update_resource,
    ControllerScratchCleanupOptions, ControllerScratchResource, LeasePosition, RecoveryRetention,
};
use crate::agent_task_lifecycle::{
    live_cook_use, AgentTaskLifecycleStore, LiveCookPlans, LiveCookUse,
};
use crate::agent_task_process_sweep::ProcessTable;

/// Recovery window of a released workspace while its volume is below reserve.
const PRESSURE_RECOVERY_WINDOW: Duration = Duration::from_secs(86_400);
/// How long a workspace that failed or was busy waits before another scan.
const RETRY_AFTER_SECONDS: i64 = 3_600;
/// A bounded pass finishing setup late can spend one of these slices on each
/// of inspection and removal, but cannot admit another workspace after expiry.
const MIN_TREE_WORK: Duration = Duration::from_millis(250);
/// Time reserved by daemon maintenance for the last admitted tree.
pub const TREE_WORK_HEADROOM: Duration = MIN_TREE_WORK.saturating_mul(2);
/// Older leases may still have a retry for the retired age gate.
const LEGACY_AGE_RETRY_REASON: &str = "tree is younger than its declared minimum age";

/// Progress recorded on a lease, so a settled workspace is never rescanned and
/// an interrupted inspection continues.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyTreeState {
    /// Nothing is left that a later pass could remove.
    #[serde(default)]
    settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inspection: Option<CheckoutTreeInspection>,
}

impl DependencyTreeState {
    pub(super) fn discard_finished_inspection(&mut self, lease: &Path) -> bool {
        if self.inspection.as_ref().is_some_and(|inspection| {
            self.settled
                || inspection.is_complete()
                || [lease.to_path_buf(), lease.join("workspace")]
                    .iter()
                    .all(|checkout| {
                        matches!(
                            checkout.join(&inspection.relative_path).try_exists(),
                            Ok(false)
                        )
                    })
        }) {
            self.inspection = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Retry {
    /// Unix seconds.
    at: i64,
    reason: String,
}

/// Trees reclaimed inside retained workspaces, apart from the whole-workspace
/// counts and bytes of the same pass.
#[derive(Debug, Default, Serialize)]
pub struct DependencyTreeReport {
    pub candidate_count: usize,
    pub removed_count: usize,
    pub estimated_bytes: u64,
    pub estimated_inodes: u64,
    pub reclaimed_bytes: u64,
    pub reclaimed_inodes: u64,
    /// Bounded unless `--full`; the counts above are always complete.
    pub trees: Vec<DependencyTree>,
    pub retained_count: usize,
    pub retained_by_reason: BTreeMap<String, usize>,
    /// Bounded unless `--full`.
    pub retained: Vec<RetainedDependencyTree>,
    /// False when the deadline or limit stopped the pass; the next one resumes.
    pub complete: bool,
    /// The pass stopped inside an admitted tree's inspection or removal.
    /// Unlike `complete`, this does not describe pagination between leases.
    pub paused_tree: bool,
    /// New entries inspected across all trees during this pass.
    pub inspected_inodes: u64,
    /// Present only while the scratch volume is below its configured reserve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_window: Option<ShortenedRecoveryWindow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DependencyTree {
    pub workspace: String,
    pub run_id: String,
    pub relative_path: String,
    pub kind: String,
    pub declared_by: String,
    pub bytes: u64,
    pub inodes: u64,
    pub removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehydrate_command: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetainedDependencyTree {
    pub workspace: String,
    pub run_id: String,
    /// Absent when the whole workspace was left alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct ShortenedRecoveryWindow {
    pub capacity: CapacityStatus,
    pub seconds: u64,
    /// Released workspaces the shortened window applies to.
    pub workspace_count: usize,
}

/// What the lease walk of the same pass needs to know.
#[derive(Default)]
pub(super) struct TreeOutcome {
    /// Leases the shortened recovery window applies to.
    shortened: HashSet<String>,
}

/// Pressure applies to workspaces already known to have no removable trees.
/// Newly settled workspaces qualify on the next whole-lease pass.
pub(super) fn prepare(
    index_path: &Path,
    recovery: &mut RecoveryRetention,
) -> Result<Option<ShortenedRecoveryWindow>> {
    let root = index_path.parent().unwrap_or(index_path);
    let capacity = preflight_capacity(
        root,
        "controller scratch",
        CapacityReserve::configured_for_path(root),
    )
    .status;
    if !matches!(
        capacity,
        CapacityStatus::Warning | CapacityStatus::Exhausted
    ) {
        return Ok(None);
    }
    recovery.trees.shortened = read_index_at_unlocked(index_path)?
        .resources
        .into_iter()
        .filter(|row| row.lifecycle_state == "released" && Path::new(&row.path).exists())
        .filter(|row| {
            row.dependency_trees
                .as_ref()
                .is_some_and(|state| state.settled)
                || !may_hold_checkout(Path::new(&row.path))
        })
        .map(|row| row.lease_id)
        .collect();
    Ok(Some(ShortenedRecoveryWindow {
        capacity,
        seconds: recovery
            .released_min_age
            .min(PRESSURE_RECOVERY_WINDOW)
            .as_secs(),
        workspace_count: recovery.trees.shortened.len(),
    }))
}

impl RecoveryRetention {
    /// The recovery window of one released lease.
    pub(super) fn released_min_age_for(&self, resource: &ControllerScratchResource) -> Duration {
        if self.trees.shortened.contains(&resource.lease_id) {
            self.released_min_age.min(PRESSURE_RECOVERY_WINDOW)
        } else {
            self.released_min_age
        }
    }
}

/// Everything that can still be using a finished attempt's workspace. Evidence
/// that cannot be read retains the workspace.
pub(super) struct WorkspaceUses {
    processes: ProcessTable,
    cooks: Result<(AgentTaskLifecycleStore, LiveCookUse)>,
    plans: LiveCookPlans,
}

impl WorkspaceUses {
    pub(super) fn read() -> Self {
        Self::read_in_store(AgentTaskLifecycleStore::from_environment())
    }

    pub(super) fn read_in_store(store: Result<AgentTaskLifecycleStore>) -> Self {
        let mut plans = LiveCookPlans::default();
        let cooks = store.and_then(|store| {
            let uses = live_cook_use(&store, &mut plans)?;
            Ok((store, uses))
        });
        Self {
            processes: ProcessTable::read(),
            cooks,
            plans,
        }
    }

    fn recheck(&mut self, resource: &ControllerScratchResource) -> Option<&'static str> {
        let Ok(lease) = Path::new(&resource.path).canonicalize() else {
            return Some("workspace path could not be resolved");
        };
        let Ok((store, _)) = &self.cooks else {
            return Some("live Cook ownership could not be read");
        };
        match self.plans.block_reason(store, &resource.run_id, &lease) {
            Ok(Some(reason)) => return Some(reason),
            Err(_) => return Some("live Cook ownership could not be read"),
            Ok(None) => {}
        }
        recovery_or_process_reason(store, resource, || ProcessTable::read().using(&lease))
    }

    pub(super) fn block_reason(
        &self,
        resource: &ControllerScratchResource,
    ) -> Option<&'static str> {
        let Ok(lease) = Path::new(&resource.path).canonicalize() else {
            return Some("workspace path could not be resolved");
        };
        let Ok((store, cooks)) = &self.cooks else {
            return Some("live Cook ownership could not be read");
        };
        if cooks.runs.contains(&resource.run_id) {
            return Some("a live Cook can still continue or retry from this workspace");
        }
        if cooks.paths.iter().any(|path| path.starts_with(&lease)) {
            return Some("a live Cook or gate uses this workspace");
        }
        recovery_or_process_reason(store, resource, || self.processes.using(&lease))
    }
}

fn recovery_or_process_reason<T>(
    store: &AgentTaskLifecycleStore,
    resource: &ControllerScratchResource,
    process_use: impl FnOnce() -> std::result::Result<Option<T>, &'static str>,
) -> Option<&'static str> {
    match crate::agent_task_service::recovery_uses_attempt(store, &resource.run_id) {
        Ok(true) => return Some("a live Cook recovery uses this workspace"),
        Err(_) => return Some("live Cook ownership could not be read"),
        Ok(false) => {}
    }
    match process_use() {
        Err(reason) => Some(reason),
        Ok(Some(_)) => Some("a live process uses this workspace"),
        Ok(None) => None,
    }
}

/// How one workspace visit ended.
enum Visit {
    Done,
    /// The deadline stopped it; the recorded state resumes it.
    Paused,
    /// A guard changed after the visit began.
    Blocked(String),
}

/// Reclaim trees only after the whole-lease walk has finished.
/// Progress is recorded per workspace, so an interrupted pass keeps it.
pub(super) fn reclaim(
    index_path: &Path,
    observation: &ObservationStore,
    recovery: &RecoveryRetention,
    options: ControllerScratchCleanupOptions,
    deadline: Option<Instant>,
    pressure: Option<ShortenedRecoveryWindow>,
    cursor: Option<&str>,
) -> Result<(DependencyTreeReport, Option<String>)> {
    let index = read_index_at_unlocked(index_path)?;
    let mut pass = Pass {
        observation,
        options,
        deadline,
        now: chrono::Utc::now(),
        report: DependencyTreeReport {
            complete: true,
            recovery_window: pressure,
            ..Default::default()
        },
    };
    let resume = cursor.and_then(LeasePosition::parse);
    let mut order: Vec<_> = index
        .resources
        .iter()
        .filter(|resource| {
            resource
                .dependency_trees
                .as_ref()
                .is_none_or(|state| !state.settled)
        })
        .filter(|resource| may_hold_checkout(Path::new(&resource.path)))
        .map(|resource| (LeasePosition::of(resource), resource))
        .filter(|(position, _)| resume.as_ref().is_none_or(|resume| position > resume))
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0));
    let mut uses = None;
    let mut visited = 0;
    let mut checkpoint = cursor.unwrap_or_default().to_string();
    for (inspected, (position, resource)) in order.into_iter().enumerate() {
        if visited >= options.limit || (inspected > 0 && pass.expired()) {
            pass.report.complete = false;
            return Ok((pass.report, Some(checkpoint)));
        }
        let previous = std::mem::replace(&mut checkpoint, position.cursor());
        let lease = Path::new(&resource.path);
        if fs::symlink_metadata(lease).is_err() {
            continue;
        }
        let mut state = resource.dependency_trees.clone().unwrap_or_default();
        if let Some(reason) = pass.lifecycle_block_reason(resource)? {
            pass.retain(resource, None, &reason);
            continue;
        }
        // A dry run leaves whole candidates on disk, and an apply can
        // leave a candidate whose destructive-boundary proof changed.
        if super::cleanup_block_reason_with_observation(
            observation,
            resource,
            lease,
            pass.now,
            options.retention_override_seconds,
            recovery.released_min_age_for(resource),
        )?
        .is_none()
        {
            continue;
        }
        // Only whole-lease cleanup can reclaim a worktree whose Git
        // registration is gone. An hourly tree retry cannot restore it.
        if super::orphaned_worktree::workspace(resource).is_some() {
            if options.apply && resource.dependency_trees.is_some() {
                let mut updated = resource.clone();
                updated.dependency_trees = None;
                update_resource(index_path, resource, &updated)?;
            }
            continue;
        }
        if let Some(retry) = state.retry.as_ref().filter(|retry| {
            retry.reason != LEGACY_AGE_RETRY_REASON && pass.now.timestamp() < retry.at
        }) {
            pass.retain(resource, None, &retry.reason);
            continue;
        }
        let uses = uses.get_or_insert_with(WorkspaceUses::read);
        if let Some(reason) = uses.block_reason(resource) {
            pass.retain(resource, None, reason);
            continue;
        }
        visited += 1;
        state.retry = None;
        let reclaimed_before = pass.report.reclaimed_inodes;
        let visit = pass.visit(resource, &mut state, uses);
        let paused = match visit {
            Ok(Visit::Done) => false,
            Ok(Visit::Paused) => true,
            Ok(Visit::Blocked(reason)) => {
                pass.retain(resource, None, &reason);
                false
            }
            Err(error) => {
                let reason = "dependency trees could not be inspected";
                pass.retain(resource, None, &format!("{reason}: {error}"));
                state.inspection = None;
                state.retry = Some(pass.retry_later(reason));
                false
            }
        };
        if options.apply {
            if state.settled
                && resource.lifecycle_state == "released"
                && pass.report.recovery_window.is_some()
            {
                pass.report.complete = false;
            }
            let mut updated = resource.clone();
            if pass.report.reclaimed_inodes != reclaimed_before {
                // A size recorded before the trees went no longer holds.
                updated.size_bytes = None;
            }
            updated.dependency_trees = Some(state);
            if updated != *resource {
                update_resource(index_path, resource, &updated)?;
            }
        }
        if paused {
            pass.report.complete = false;
            pass.report.paused_tree = true;
            return Ok((pass.report, Some(previous)));
        }
    }

    Ok((pass.report, None))
}

/// A cheap check that spares Git a call for every lease without a checkout.
fn may_hold_checkout(lease: &Path) -> bool {
    [lease.join(".git"), lease.join("workspace/.git")]
        .iter()
        .any(|git| fs::symlink_metadata(git).is_ok())
}

/// The lease's own checkout. One reached through a symlink is not the lease's.
fn owned_checkout(resource: &ControllerScratchResource) -> Option<PathBuf> {
    let lease = Path::new(&resource.path).canonicalize().ok()?;
    let checkout = git_safety_path(resource, &lease)?;
    (checkout.canonicalize().ok()? == checkout).then_some(checkout)
}

struct Pass<'a> {
    observation: &'a ObservationStore,
    options: ControllerScratchCleanupOptions,
    deadline: Option<Instant>,
    now: chrono::DateTime<chrono::Utc>,
    report: DependencyTreeReport,
}

impl Pass<'_> {
    fn expired(&self) -> bool {
        self.deadline.is_some_and(|end| Instant::now() >= end)
    }

    fn retry_later(&self, reason: &str) -> Retry {
        Retry {
            at: self.now.timestamp() + RETRY_AFTER_SECONDS,
            reason: reason.to_string(),
        }
    }

    /// Whole-workspace lifecycle guards with the retention window set aside:
    /// trees do not wait for it.
    fn lifecycle_block_reason(
        &self,
        resource: &ControllerScratchResource,
    ) -> Result<Option<String>> {
        cleanup_lifecycle_block_reason(
            self.observation,
            resource,
            Path::new(&resource.path),
            self.now,
            Some(0),
            Duration::ZERO,
        )
    }

    fn visit(
        &mut self,
        resource: &ControllerScratchResource,
        state: &mut DependencyTreeState,
        uses: &mut WorkspaceUses,
    ) -> Result<Visit> {
        let Some(checkout) = owned_checkout(resource) else {
            let reason = "workspace is not a checkout this lease owns";
            self.retain(resource, None, reason);
            state.retry = Some(self.retry_later(reason));
            return Ok(Visit::Done);
        };
        let mut retry: Option<Retry> = None;
        let mut trees = checkout_trees(&checkout)?;
        for tree in &trees.retained {
            self.retain(resource, Some(&tree.relative_path), &tree.reason);
            if tree.transient {
                retry = earliest(retry, self.retry_later(&tree.reason));
            }
        }
        // Finish an interrupted inspection before starting another.
        let resumed = state.inspection.take();
        let resumed_path = resumed.as_ref().map(|resume| resume.relative_path.clone());
        trees
            .removable
            .sort_by_key(|tree| Some(&tree.relative_path) != resumed_path.as_ref());
        let mut resumed = resumed;
        let inspection_deadline = self
            .deadline
            .map(|end| end.max(Instant::now() + MIN_TREE_WORK));
        let next_tree_deadline = inspection_deadline;
        #[cfg(test)]
        let next_tree_deadline = tests::EXPIRE_BETWEEN_TREES.with(|expire| {
            if expire.get() {
                self.deadline
            } else {
                next_tree_deadline
            }
        });
        for (index, tree) in trees.removable.iter().enumerate() {
            if index > 0 && next_tree_deadline.is_some_and(|end| Instant::now() >= end) {
                state.inspection =
                    Some(CheckoutTreeInspection::new(&checkout, &tree.relative_path));
                return Ok(Visit::Paused);
            }
            let before = resumed
                .as_ref()
                .filter(|row| row.relative_path == tree.relative_path)
                .map_or(0, |row| row.inodes);
            let inspection = inspect_checkout_tree(
                &checkout,
                &tree.relative_path,
                resumed.take(),
                inspection_deadline,
            )?;
            self.report.inspected_inodes += inspection.inodes.saturating_sub(before);
            if !inspection.is_complete() {
                state.inspection = Some(inspection);
                return Ok(Visit::Paused);
            }
            if let Some(reason) = inspection.block_reason() {
                self.retain(resource, Some(&tree.relative_path), reason);
                continue;
            }
            self.report.candidate_count += 1;
            self.report.estimated_bytes += inspection.bytes;
            self.report.estimated_inodes += inspection.inodes;
            let mut row = DependencyTree {
                workspace: checkout.display().to_string(),
                run_id: resource.run_id.clone(),
                relative_path: tree.relative_path.clone(),
                kind: tree.kind.clone(),
                declared_by: tree.declared_by.clone(),
                bytes: inspection.bytes,
                inodes: inspection.inodes,
                removed: false,
                rehydrate_command: tree.rehydrate_command.clone(),
            };
            if !self.options.apply {
                self.present(row);
                continue;
            }
            // Inspection can take a while. Prove every guard again right here.
            if let Some(reason) = self.lifecycle_block_reason(resource)? {
                self.present(row);
                return Ok(Visit::Blocked(reason));
            }
            if let Some(reason) = uses.recheck(resource) {
                self.present(row);
                return Ok(Visit::Blocked(reason.to_string()));
            }
            let removal =
                remove_checkout_tree(&checkout, tree, inspection_deadline, MIN_TREE_WORK)?;
            self.report.removed_count += usize::from(removal.complete);
            self.report.reclaimed_bytes += removal.bytes;
            self.report.reclaimed_inodes += removal.inodes;
            row.removed = removal.complete;
            self.present(row);
            if let Some(tree) = removal.retained {
                self.retain(resource, Some(&tree.relative_path), &tree.reason);
                if tree.transient {
                    retry = earliest(retry, self.retry_later(&tree.reason));
                }
            } else if !removal.complete {
                return Ok(Visit::Paused);
            }
        }
        state.settled = retry.is_none();
        state.retry = retry;
        Ok(Visit::Done)
    }

    fn present(&mut self, row: DependencyTree) {
        if self.options.full || self.report.trees.len() < self.detail_limit() {
            self.report.trees.push(row);
        }
    }

    fn retain(
        &mut self,
        resource: &ControllerScratchResource,
        relative_path: Option<&str>,
        reason: &str,
    ) {
        self.report.retained_count += 1;
        // Error detail belongs in the row, not in a summary key.
        let key = reason.split(": ").next().unwrap_or(reason);
        *self
            .report
            .retained_by_reason
            .entry(key.to_string())
            .or_default() += 1;
        if self.options.full || self.report.retained.len() < self.detail_limit() {
            self.report.retained.push(RetainedDependencyTree {
                workspace: resource.path.clone(),
                run_id: resource.run_id.clone(),
                relative_path: relative_path.map(str::to_string),
                reason: reason.to_string(),
            });
        }
    }

    fn detail_limit(&self) -> usize {
        self.options.limit.min(OutputBudget::COLLECTION.max_items)
    }
}

fn earliest(current: Option<Retry>, next: Retry) -> Option<Retry> {
    Some(match current {
        Some(current) if current.at <= next.at => current,
        _ => next,
    })
}

#[cfg(test)]
mod tests;
