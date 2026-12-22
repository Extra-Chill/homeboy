//! File-backed state of terminal runs that retention already released
//! (Extra-Chill/homeboy#20430).
//!
//! Terminal-run retention removes a run's `agent-task-runs/<run>/` directory
//! together with its row. Rows deleted before that existed, or by any other
//! path, left their directories behind, and nothing ever pruned the
//! `agent-task-cooks/<cook>/` directories whose attempts are gone. This module
//! is the second half of the same retention pass: after the row page it walks
//! both roots in name order, bounded by the pass limit and deadline, and
//! resumes from the retention cursor.
//!
//! The verdicts stay with their owners. A run directory is released only when
//! the observation store holds no row for it (the lifecycle store reads the
//! same row), no active task worktree claims it, and it is older than the
//! agent-task retention window. A Cook directory is released only when the
//! registered [`CookRetentionProvider`] (the Cook layer, which owns the Cook
//! index, the attempt records and the driver lock) says it has settled.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use super::persisted_cleanup::symlink_metadata_if_exists;
use super::remove_persisted_artifact_bytes;
use crate::cleanup::path_usage::{measure_path, PathUsageOptions};
use crate::observation::{ObservationStore, RunRecord};
use crate::worktree_provider::WorktreeTerminalDisposition;
use crate::Result;

pub(super) const RUN_STATE_ROOT: &str = "agent-task-runs";
const COOK_STATE_ROOT: &str = "agent-task-cooks";

/// The Cook layer's answer to "may this Cook's directory go?".
pub trait CookRetentionProvider: Send + Sync {
    /// Whether the Cook stored as `cook_id` under `data_root` has settled:
    /// every attempt it declares is gone from the store and nothing live
    /// (an active run, a claimed continuation, a held driver lock) owns it.
    fn cook_settled(&self, data_root: &Path, cook_id: &str) -> Result<bool>;

    /// Whether `run` recorded an outcome and nothing live (another attempt, a
    /// pending continuation, a held driver lock) still carries its Cook. Asks
    /// no network service.
    fn run_ended(&self, data_root: &Path, run: &RunRecord) -> bool;

    /// Whether Cook, recovery or publication still owns a terminal run.
    fn retains_run(&self, data_root: &Path, run: &RunRecord, walk: &mut CookRetentionWalk) -> bool;
}

/// What one retention pass shares between its ownership checks.
pub struct CookRetentionWalk {
    /// One network budget per pass, also bounded by the caller's deadline.
    pub deadline: Instant,
    /// Whether each publication asked about in this pass has settled, by URL,
    /// so runs sharing a publication ask once.
    pub settled_publications: HashMap<String, bool>,
}

impl CookRetentionWalk {
    pub fn new(deadline: Option<SystemTime>) -> Self {
        let budget = Duration::from_secs(5);
        let budget = deadline.map_or(budget, |deadline| {
            budget.min(
                deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or_default(),
            )
        });
        Self {
            deadline: Instant::now() + budget,
            settled_publications: HashMap::new(),
        }
    }
}

/// Without the Cook layer nothing can prove a Cook settled, so none is pruned.
struct NoopCookRetentionProvider;

impl CookRetentionProvider for NoopCookRetentionProvider {
    fn cook_settled(&self, _data_root: &Path, _cook_id: &str) -> Result<bool> {
        Ok(false)
    }

    fn run_ended(&self, _data_root: &Path, run: &RunRecord) -> bool {
        // Without a lifecycle reader, ownership of real agent-task runs is unknown.
        run.metadata_json.get("agent_task_run").is_none()
    }

    fn retains_run(
        &self,
        data_root: &Path,
        run: &RunRecord,
        _walk: &mut CookRetentionWalk,
    ) -> bool {
        !self.run_ended(data_root, run)
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn CookRetentionProvider,
    noop: NoopCookRetentionProvider,
    /// Register the Cook settlement verdict terminal-run retention asks before
    /// pruning a Cook directory. Called once at startup by the Cook layer.
    register: pub fn register_cook_retention_provider,
    with: fn with_cook_retention_provider,
}

pub(super) fn cook_retains_run(
    store: &ObservationStore,
    data_root: &Path,
    run_id: &str,
    walk: &mut CookRetentionWalk,
) -> Result<bool> {
    let Some(run) = store.get_run(run_id)? else {
        return Ok(true);
    };
    Ok(with_cook_retention_provider(|provider| {
        provider.retains_run(data_root, &run, walk)
    }))
}

/// How each of `run_ids` ended, for the runs that did. A live, unknown or
/// missing run has no entry. Statuses are read first, so only a run that
/// already recorded an outcome is loaded to ask the Cook layer about it.
///
/// A spent `deadline` stops the walk once it has found one ended run; a later
/// pass continues, because settled records are not asked about again.
pub(crate) fn ended_run_dispositions(
    data_root: &Path,
    run_ids: &[String],
    deadline: Option<SystemTime>,
) -> Result<HashMap<String, WorktreeTerminalDisposition>> {
    let mut ended = HashMap::new();
    let database = crate::paths::observation_db_in_root(data_root);
    if run_ids.is_empty() || !database.exists() {
        return Ok(ended);
    }
    let store = ObservationStore::open_initialized_at(database)?;
    for (run_id, status) in store.run_statuses(run_ids)? {
        if !ended.is_empty() && deadline.is_some_and(|deadline| SystemTime::now() >= deadline) {
            break;
        }
        let Some(disposition) = WorktreeTerminalDisposition::from_run_status(status) else {
            continue;
        };
        let Some(run) = store.get_run(&run_id)? else {
            continue;
        };
        if with_cook_retention_provider(|provider| provider.run_ended(data_root, &run)) {
            ended.insert(run_id, disposition);
        }
    }
    Ok(ended)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FileStateRoot {
    Runs,
    Cooks,
}

impl FileStateRoot {
    fn directory(self) -> &'static str {
        match self {
            Self::Runs => RUN_STATE_ROOT,
            Self::Cooks => COOK_STATE_ROOT,
        }
    }
}

/// Resume position of the file-state walk: the root being walked and the last
/// entry name it visited there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileStateCursor {
    pub root: FileStateRoot,
    pub after: Option<String>,
}

impl FileStateCursor {
    pub(super) fn start() -> Self {
        Self {
            root: FileStateRoot::Runs,
            after: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TerminalRunFileStateSummary {
    pub inspected_count: usize,
    /// Run directories with no run row, past the agent-task window.
    pub orphaned_run_directory_count: usize,
    /// Cook directories whose Cook has settled, past the agent-task window.
    pub settled_cook_directory_count: usize,
    pub removed_directory_count: usize,
    /// Planned directories whose removal failed; a later pass retries them.
    pub skipped_directory_count: usize,
    pub planned_size_bytes: u64,
    pub removed_size_bytes: u64,
}

impl TerminalRunFileStateSummary {
    pub fn planned_directory_count(&self) -> usize {
        self.orphaned_run_directory_count + self.settled_cook_directory_count
    }
}

pub(super) struct FileStateSweep<'a> {
    pub store: &'a ObservationStore,
    pub data_root: &'a Path,
    pub worktree_owners: &'a HashSet<String>,
    /// Directories modified at or after this instant are recent and kept.
    pub stale_before: SystemTime,
    pub apply: bool,
    pub limit: usize,
    pub deadline: Option<SystemTime>,
}

impl FileStateSweep<'_> {
    /// Walk from `position`. Returns the position to resume from, or `None`
    /// once both roots are exhausted. `progressed` says whether this pass has
    /// already removed something: a spent deadline still lets the first
    /// removal of a pass happen, so a pass with no budget left makes progress.
    pub(super) fn run(
        &self,
        mut position: FileStateCursor,
        mut progressed: bool,
        summary: &mut TerminalRunFileStateSummary,
    ) -> Result<Option<FileStateCursor>> {
        let mut inspected = 0;
        loop {
            let root = self.data_root.join(position.root.directory());
            for name in entry_names_after(&root, position.after.as_deref())? {
                let spent = self
                    .deadline
                    .is_some_and(|deadline| SystemTime::now() >= deadline);
                if inspected >= self.limit || (spent && progressed) {
                    return Ok(Some(position));
                }
                inspected += 1;
                summary.inspected_count += 1;
                if self.release(position.root, &root, &name, summary)? {
                    progressed = true;
                }
                position.after = Some(name);
            }
            match position.root {
                FileStateRoot::Runs => {
                    position = FileStateCursor {
                        root: FileStateRoot::Cooks,
                        after: None,
                    }
                }
                FileStateRoot::Cooks => return Ok(None),
            }
        }
    }

    /// Plan, and on apply remove, one entry. Returns whether it was planned.
    fn release(
        &self,
        kind: FileStateRoot,
        root: &Path,
        name: &str,
        summary: &mut TerminalRunFileStateSummary,
    ) -> Result<bool> {
        let path = root.join(name);
        let Some(metadata) = symlink_metadata_if_exists(&path)? else {
            return Ok(false);
        };
        if !metadata.is_dir() || !metadata.modified().is_ok_and(|at| at < self.stale_before) {
            return Ok(false);
        }
        let released = match kind {
            FileStateRoot::Runs => {
                !self.worktree_owners.contains(name) && self.store.get_run(name)?.is_none()
            }
            FileStateRoot::Cooks => with_cook_retention_provider(|provider| {
                provider.cook_settled(self.data_root, name)
            })?,
        };
        if !released {
            return Ok(false);
        }
        let bytes = measure_path(&path, PathUsageOptions::default())
            .map(|measured| measured.usage.logical_bytes)
            .unwrap_or(0);
        match kind {
            FileStateRoot::Runs => summary.orphaned_run_directory_count += 1,
            FileStateRoot::Cooks => summary.settled_cook_directory_count += 1,
        }
        summary.planned_size_bytes += bytes;
        if self.apply {
            match remove_persisted_artifact_bytes(&path, root) {
                Ok(_) => {
                    summary.removed_directory_count += 1;
                    summary.removed_size_bytes += bytes;
                }
                Err(_) => summary.skipped_directory_count += 1,
            }
        }
        Ok(true)
    }
}

/// Entry names under `root` after `after`, in name order. A missing root has
/// no entries.
fn entry_names_after(root: &Path, after: Option<&str>) -> Result<Vec<String>> {
    if !fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(root).map_err(|error| {
        crate::Error::internal_io(error.to_string(), Some(format!("read {}", root.display())))
    })?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| after.is_none_or(|after| name.as_str() > after))
        .collect();
    names.sort_unstable();
    Ok(names)
}
