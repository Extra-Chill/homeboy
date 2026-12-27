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

use std::collections::{BTreeMap, HashMap, HashSet};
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
    cleanup_lifecycle_block_reason, git_safety_path, read_index_at_unlocked, unless_full,
    with_index_lock, write_index_at_unlocked, ControllerScratchCleanupOptions,
    ControllerScratchResource, RecoveryRetention,
};
use crate::agent_task_lifecycle::{live_cook_use, AgentTaskLifecycleStore, LiveCookUse};
use crate::agent_task_process_sweep::ProcessTable;

/// Recovery window of a released workspace while its volume is below reserve.
const PRESSURE_RECOVERY_WINDOW: Duration = Duration::from_secs(86_400);
/// How long a workspace that failed or was busy waits before another scan.
const RETRY_AFTER_SECONDS: i64 = 3_600;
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
    /// Bytes and inodes a dry run left in place, by lease.
    pending: HashMap<String, (u64, u64)>,
}

impl TreeOutcome {
    /// Size of a whole-workspace candidate without the trees a dry run already
    /// reported, because an apply removes those first.
    pub(super) fn workspace_size(
        &self,
        resource: &ControllerScratchResource,
        measured: Option<(u64, u64)>,
    ) -> (Option<u64>, Option<u64>) {
        let Some((bytes, inodes)) = self.pending.get(&resource.lease_id) else {
            return (
                resource.size_bytes.or(measured.map(|(bytes, _)| bytes)),
                measured.map(|(_, inodes)| inodes),
            );
        };
        measured
            .map(|(all_bytes, all_inodes)| {
                (
                    all_bytes.saturating_sub(*bytes),
                    all_inodes.saturating_sub(*inodes),
                )
            })
            .unzip()
    }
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

    /// The same window at the deletion boundary: a workspace that came into use
    /// since the pass began gets its full window back.
    pub(super) fn released_min_age_before_removal(
        &self,
        resource: &ControllerScratchResource,
    ) -> Duration {
        if self.trees.shortened.contains(&resource.lease_id)
            && WorkspaceUses::read().block_reason(resource).is_some()
        {
            return self.released_min_age;
        }
        self.released_min_age_for(resource)
    }
}

/// Everything that can still be using a finished attempt's workspace. Evidence
/// that cannot be read retains the workspace.
struct WorkspaceUses {
    processes: ProcessTable,
    cooks: Result<(AgentTaskLifecycleStore, LiveCookUse)>,
}

impl WorkspaceUses {
    fn read() -> Self {
        Self {
            processes: ProcessTable::read(),
            cooks: AgentTaskLifecycleStore::from_environment().and_then(|store| {
                let uses = live_cook_use(&store)?;
                Ok((store, uses))
            }),
        }
    }

    fn block_reason(&self, resource: &ControllerScratchResource) -> Option<&'static str> {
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
        match crate::agent_task_service::recovery_uses_attempt(store, &resource.run_id) {
            Ok(true) => return Some("a live Cook recovery uses this workspace"),
            Err(_) => return Some("live Cook ownership could not be read"),
            Ok(false) => {}
        }
        match self.processes.using(&lease) {
            Err(reason) => Some(reason),
            Ok(Some(_)) => Some("a live process uses this workspace"),
            Ok(None) => None,
        }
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

/// Reclaim trees of finished attempts, then decide which released workspaces
/// the volume's free capacity no longer affords a full recovery window.
/// Progress is recorded per workspace, so an interrupted pass keeps it.
pub(super) fn reclaim(
    index_path: &Path,
    observation: &ObservationStore,
    recovery: &mut RecoveryRetention,
    options: ControllerScratchCleanupOptions,
    deadline: Option<Instant>,
) -> Result<DependencyTreeReport> {
    // Leave the lease walk its share of the pass.
    let deadline = deadline.map(|end| {
        let now = Instant::now();
        now + end.saturating_duration_since(now) / 2
    });
    with_index_lock(index_path, || {
        let mut index = read_index_at_unlocked(index_path)?;
        let mut pass = Pass {
            observation,
            options,
            deadline,
            now: chrono::Utc::now(),
            report: DependencyTreeReport {
                complete: true,
                ..Default::default()
            },
            pending: HashMap::new(),
        };
        let mut order: Vec<usize> = (0..index.resources.len()).collect();
        order.sort_by(|left, right| {
            let key = |position: usize| {
                let resource = &index.resources[position];
                (&resource.created_at, &resource.path)
            };
            key(*left).cmp(&key(*right))
        });
        let mut uses = None;
        let mut visited = 0;
        // Released leases with no tree left that a later pass could remove.
        let mut settled = Vec::new();
        for position in order {
            let resource = &index.resources[position];
            let lease = Path::new(&resource.path);
            if fs::symlink_metadata(lease).is_err() {
                continue;
            }
            let mut state = resource.dependency_trees.clone().unwrap_or_default();
            if state.settled || !may_hold_checkout(lease) {
                settled.push(position);
                continue;
            }
            if let Some(reason) = pass.lifecycle_block_reason(resource)? {
                pass.retain(resource, None, &reason);
                continue;
            }
            if let Some(retry) = state.retry.as_ref().filter(|retry| {
                retry.reason != LEGACY_AGE_RETRY_REASON && pass.now.timestamp() < retry.at
            }) {
                pass.retain(resource, None, &retry.reason);
                continue;
            }
            if let Some(reason) = uses
                .get_or_insert_with(WorkspaceUses::read)
                .block_reason(resource)
            {
                pass.retain(resource, None, reason);
                continue;
            }
            if visited >= options.limit || (visited > 0 && pass.expired()) {
                pass.report.complete = false;
                break;
            }
            visited += 1;
            state.retry = None;
            let reclaimed_before = pass.report.reclaimed_inodes;
            let visit = pass.visit(resource, &mut state);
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
            if state.settled {
                settled.push(position);
            }
            if options.apply {
                let resource = &mut index.resources[position];
                if pass.report.reclaimed_inodes != reclaimed_before {
                    // A size recorded before the trees went no longer holds.
                    resource.size_bytes = None;
                }
                resource.dependency_trees = Some(state);
                // Progress only: losing it costs the next pass a rescan.
                unless_full(index_path, write_index_at_unlocked(index_path, &index))?;
            }
            if paused {
                pass.report.complete = false;
                break;
            }
        }

        // Freed trees count: capacity is read only after they are gone.
        let root = index_path.parent().unwrap_or(index_path);
        let capacity = preflight_capacity(
            root,
            "controller scratch",
            CapacityReserve::configured_for_path(root),
        )
        .status;
        if matches!(
            capacity,
            CapacityStatus::Warning | CapacityStatus::Exhausted
        ) {
            recovery.trees.shortened = settled
                .into_iter()
                .map(|position| &index.resources[position])
                .filter(|resource| resource.lifecycle_state == "released")
                .filter(|resource| {
                    uses.get_or_insert_with(WorkspaceUses::read)
                        .block_reason(resource)
                        .is_none()
                })
                .map(|resource| resource.lease_id.clone())
                .collect();
            pass.report.recovery_window = Some(ShortenedRecoveryWindow {
                capacity,
                seconds: recovery
                    .released_min_age
                    .min(PRESSURE_RECOVERY_WINDOW)
                    .as_secs(),
                workspace_count: recovery.trees.shortened.len(),
            });
        }
        recovery.trees.pending = pass.pending;
        Ok(pass.report)
    })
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
    pending: HashMap<String, (u64, u64)>,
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
        for tree in &trees.removable {
            let inspection = inspect_checkout_tree(
                &checkout,
                &tree.relative_path,
                resumed.take(),
                self.deadline,
            )?;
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
                let pending = self.pending.entry(resource.lease_id.clone()).or_default();
                pending.0 += inspection.bytes;
                pending.1 += inspection.inodes;
                self.present(row);
                continue;
            }
            // Inspection can take a while. Prove every guard again right here.
            if let Some(reason) = self.lifecycle_block_reason(resource)? {
                self.present(row);
                return Ok(Visit::Blocked(reason));
            }
            if let Some(reason) = WorkspaceUses::read().block_reason(resource) {
                self.present(row);
                return Ok(Visit::Blocked(reason.to_string()));
            }
            let removal = remove_checkout_tree(&checkout, tree, self.deadline)?;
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
