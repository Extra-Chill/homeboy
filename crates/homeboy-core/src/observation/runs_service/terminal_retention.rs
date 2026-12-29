use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Duration, Utc};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::persisted_cleanup::{
    classify_persisted_artifact, persisted_artifact_path_from_record, symlink_metadata_if_exists,
};
use super::terminal_file_state::{
    cook_retains_run, CookRetentionWalk, FileStateCursor, FileStateSweep,
    TerminalRunFileStateSummary, RUN_STATE_ROOT,
};
use super::{remove_persisted_artifact_bytes, PersistedArtifactCleanupRow};
use crate::cleanup::path_usage::{measure_path, PathUsageOptions};
use crate::error::posix_quote_arg;
use crate::observation::run_retention_policy::TerminalRunPosition;
use crate::observation::{ObservationStore, TerminalRunAgePolicy};
use crate::{Error, Result};

const CHECKPOINT_FILE: &str = "terminal-run-retention.json";
const RESUME_CURSOR: &str = "@latest";
const ARTIFACT_PAGE_LIMIT: usize = 10_000;

#[derive(Debug, Clone)]
pub struct TerminalRunRetentionOptions {
    pub apply: bool,
    pub age_policy: TerminalRunAgePolicy,
    pub limit: i64,
    pub cursor: Option<String>,
    pub deadline: Option<SystemTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetentionCursor {
    as_of_micros: i64,
    age_policy: TerminalRunAgePolicy,
    limit: i64,
    after: Option<TerminalRunPosition>,
    /// Set once the row walk finished and the pass moved on to the
    /// file-backed state of released runs and Cooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_state: Option<FileStateCursor>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TerminalRunArtifactSummary {
    pub inspected_count: usize,
    pub planned_record_count: usize,
    pub removed_path_count: usize,
    pub planned_size_bytes: u64,
    pub removed_size_bytes: u64,
    /// Only unsafe local paths need individual artifact detail.
    pub blockers: Vec<PersistedArtifactCleanupRow>,
    pub blocker_count: usize,
    pub artifact_limit_blocked_run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalRunRetentionOutcome {
    pub dry_run: bool,
    pub older_than_days: i64,
    pub age_policy: TerminalRunAgePolicy,
    pub candidate_run_ids: Vec<String>,
    pub artifact_cleanup: TerminalRunArtifactSummary,
    pub lifecycle_directories: Vec<TerminalRunLifecycleDirectory>,
    /// Run state, run artifacts and Cook directories whose owners retention already released.
    pub file_state: TerminalRunFileStateSummary,
    pub skipped_run_ids: Vec<String>,
    pub removed_run_count: usize,
    pub estimated_bytes: u64,
    pub reclaimed_bytes: u64,
    pub checkpoint_path: Option<PathBuf>,
    pub next_cursor: Option<String>,
    pub continuation_command: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalRunLifecycleDirectory {
    pub run_id: String,
    pub path: PathBuf,
    pub exists: bool,
    pub size_bytes: u64,
}

fn command(cursor: &str, apply: bool) -> String {
    format!(
        "homeboy --placement local cleanup --include terminal-runs{} --cursor {}",
        if apply { " --apply" } else { "" },
        posix_quote_arg(cursor)
    )
}

fn encode_cursor(cursor: &RetentionCursor) -> Result<String> {
    serde_json::to_string(cursor).map_err(|error| Error::internal_json(error.to_string(), None))
}

fn checkpoint(
    path: &Path,
    cursor: &RetentionCursor,
    summary: Option<&TerminalRunRetentionOutcome>,
) -> Result<()> {
    use crate::io::{write_output_file_atomically, OutputWriteOptions};
    let value = json!({"cursor": cursor, "last_page": summary});
    write_output_file_atomically(path, value.to_string(), OutputWriteOptions::file()).map_err(
        |error| Error::internal_io(error.to_string(), Some(format!("write {}", path.display()))),
    )
}

fn invalid_cursor(message: String) -> Error {
    Error::validation_invalid_argument("cursor", message, None, None)
}

fn parse_cursor(raw: &str) -> Result<RetentionCursor> {
    serde_json::from_str(raw).map_err(|error| invalid_cursor(error.to_string()))
}

/// Automatic passes only reuse a valid inline cursor for their current policy.
/// Manual continuations can still use the policy and scope of the original walk.
#[must_use]
pub fn terminal_run_cursor_matches_policy(raw: &str, age_policy: TerminalRunAgePolicy) -> bool {
    parse_cursor(raw)
        .is_ok_and(|cursor| cursor.age_policy == age_policy && validate_cursor(&cursor).is_ok())
}

fn load_cursor(options: &TerminalRunRetentionOptions, path: &Path) -> Result<RetentionCursor> {
    let cursor = match options.cursor.as_deref() {
        None => RetentionCursor {
            as_of_micros: Utc::now().timestamp_micros(),
            age_policy: options.age_policy,
            limit: options.limit.clamp(1, 1000),
            after: None,
            file_state: None,
        },
        Some(RESUME_CURSOR) => {
            let raw = fs::read(path).map_err(|error| {
                Error::internal_io(error.to_string(), Some(format!("read {}", path.display())))
            })?;
            let saved: Value =
                serde_json::from_slice(&raw).map_err(|error| invalid_cursor(error.to_string()))?;
            serde_json::from_value(saved["cursor"].clone())
                .map_err(|error| invalid_cursor(error.to_string()))?
        }
        Some(raw) => parse_cursor(raw)?,
    };
    validate_cursor(&cursor)?;
    Ok(cursor)
}

fn validate_cursor(cursor: &RetentionCursor) -> Result<()> {
    let as_of = cursor_time(cursor)?;
    let days = cursor.age_policy.default_days;
    if days < 0
        || Duration::try_days(days)
            .and_then(|age| as_of.checked_sub_signed(age))
            .is_none()
    {
        return Err(Error::validation_invalid_argument(
            "older_than_days",
            "retention age is outside the supported range",
            Some(days.to_string()),
            None,
        ));
    }
    if !(1..=1000).contains(&cursor.limit) || as_of > Utc::now() {
        return Err(invalid_cursor(
            "invalid terminal-run retention page scope".to_string(),
        ));
    }
    Ok(())
}

fn cursor_time(cursor: &RetentionCursor) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_micros(cursor.as_of_micros).ok_or_else(|| {
        Error::validation_invalid_argument("cursor", "invalid retention cutoff time", None, None)
    })
}

/// Plan dependent artifacts once per bounded run page, then revalidate paths
/// immediately before unlinking them. Cursor advancement follows database
/// deletion, so interrupted pages can be replayed without losing provenance.
pub fn retain_terminal_runs(
    options: TerminalRunRetentionOptions,
    mut progress: impl FnMut(Value),
) -> Result<TerminalRunRetentionOutcome> {
    progress(json!({"phase": "select_terminal_runs"}));
    let mut store = ObservationStore::open_initialized()?;
    let data_root = store
        .data_root()
        .ok_or_else(|| Error::internal_unexpected("observation store has no resolvable data root"))?
        .to_path_buf();
    let checkpoint_path = data_root.join(CHECKPOINT_FILE);
    // Only one apply may own the latest checkpoint. Inspection never takes this lock.
    let _lock = if options.apply {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(checkpoint_path.with_extension("lock"))
            .map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("open terminal retention lock".to_string()),
                )
            })?;
        if !lock.try_lock_exclusive().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("lock terminal retention".to_string()),
            )
        })? {
            return Err(Error::cleanup_category_locked(
                "terminal-run retention apply",
            ));
        }
        Some(lock)
    } else {
        None
    };
    let mut cursor = load_cursor(&options, &checkpoint_path)?;
    let cutoffs = cursor.age_policy.cutoffs(cursor_time(&cursor)?);
    // A walk already past its rows resumes in the file-backed state.
    let mut page = if cursor.file_state.is_some() {
        Vec::new()
    } else {
        store.terminal_run_page(&cutoffs, cursor.after.as_ref(), cursor.limit)?
    };
    let more = page.len() > cursor.limit as usize;
    page.truncate(cursor.limit as usize);
    let candidate_run_ids: Vec<_> = page.iter().map(|(key, _)| key.id.clone()).collect();
    let mut output = TerminalRunRetentionOutcome {
        dry_run: !options.apply,
        older_than_days: cursor.age_policy.default_days,
        age_policy: cursor.age_policy,
        candidate_run_ids,
        artifact_cleanup: TerminalRunArtifactSummary::default(),
        lifecycle_directories: Vec::new(),
        file_state: TerminalRunFileStateSummary::default(),
        skipped_run_ids: Vec::new(),
        removed_run_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
        checkpoint_path: options.apply.then(|| checkpoint_path.clone()),
        next_cursor: None,
        continuation_command: None,
    };
    if options.apply {
        checkpoint(&checkpoint_path, &cursor, None)?;
    }
    progress(json!({
        "phase": "plan_terminal_artifacts", "candidate_count": page.len(),
        "checkpoint_path": output.checkpoint_path,
        "resume_command": options.apply.then(|| command(RESUME_CURSOR, true)),
    }));
    if options.apply {
        // A finished run whose worktree record was never finalized would
        // otherwise be held forever (#20267).
        crate::worktree::settle_terminal_task_worktrees_in_root(&data_root, options.deadline)?;
    }
    let worktree_owners = crate::worktree::run_ids_owning_active_worktrees_in_root(&data_root)?;
    let artifact_root = store.artifact_root()?;
    let eligible: Vec<_> = output
        .candidate_run_ids
        .iter()
        .filter(|id| !worktree_owners.contains(*id))
        .cloned()
        .collect();
    let mut artifacts_by_run = HashMap::<_, Vec<_>>::new();
    let mut artifacts = store.terminal_retention_artifacts(&eligible, ARTIFACT_PAGE_LIMIT + 1)?;
    // The extra row identifies the first run whose dependencies may be incomplete.
    // Never release that run's provenance from a truncated plan.
    let overflow = (artifacts.len() > ARTIFACT_PAGE_LIMIT)
        .then(|| artifacts.pop().expect("artifact lookahead").artifact.run_id);
    for artifact in artifacts {
        artifacts_by_run
            .entry(artifact.artifact.run_id.clone())
            .or_default()
            .push(artifact);
    }
    let lifecycle_root = data_root.join(RUN_STATE_ROOT);
    let mut deleted = Vec::new();
    let mut processed = 0;
    let mut walk = CookRetentionWalk::new(options.deadline);
    for (index, (key, kind)) in page.iter().enumerate() {
        // The first run of a pass always proceeds, so a pass whose budget
        // is already spent still makes progress.
        if index > 0
            && options
                .deadline
                .is_some_and(|deadline| SystemTime::now() >= deadline)
        {
            break;
        }
        progress(
            json!({"phase": "terminal_run_item", "run_id": key.id, "processed": index, "candidate_count": page.len(), "resume_command": options.apply.then(|| command(RESUME_CURSOR, true))}),
        );
        let truncated = overflow.as_ref() == Some(&key.id);
        if truncated && eligible.first() != Some(&key.id) {
            break;
        }
        // A single run exceeding the entire budget cannot fit on a fresh page.
        // Report it as a blocker and let the next page reach other runs.
        if truncated {
            output.artifact_cleanup.artifact_limit_blocked_run_id = Some(key.id.clone());
        }
        let allowed = !truncated
            && !worktree_owners.contains(&key.id)
            && (!options.apply || store.is_terminal_retention_candidate(key, &cutoffs)?)
            && (kind != "agent-task" || !cook_retains_run(&store, &data_root, &key.id, &mut walk)?);
        if !allowed
            || !process_run(
                &key.id,
                kind,
                &artifact_root,
                &lifecycle_root,
                artifacts_by_run.remove(&key.id).unwrap_or_default(),
                &mut output,
            )?
        {
            output.skipped_run_ids.push(key.id.clone());
        } else if options.apply {
            deleted.push(key.id.clone());
        }
        cursor.after = Some(key.clone());
        processed = index + 1;
        if truncated {
            break;
        }
    }
    if options.apply {
        progress(
            json!({"phase": "compact_terminal_records", "processed": processed, "resume_command": command(RESUME_CURSOR, true)}),
        );
        if !deleted.is_empty() {
            output.removed_run_count = store.delete_terminal_runs(&deleted)?;
        } else {
            // Repair and earlier retention passes may have left a freelist
            // even when this page has no rows to delete.
            store.reclaim_retention_pages()?;
        }
    }
    let rows_pending = more || processed < page.len();
    if !rows_pending {
        progress(json!({"phase": "terminal_file_state"}));
        // Without a run row there is no outcome to age by.
        let stale_before = cursor_time(&cursor)?
            .checked_sub_signed(Duration::days(cursor.age_policy.default_days))
            .map(SystemTime::from)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let position = cursor
            .file_state
            .take()
            .unwrap_or_else(FileStateCursor::start);
        cursor.file_state = FileStateSweep {
            store: &store,
            data_root: &data_root,
            artifact_root: &artifact_root,
            worktree_owners: &worktree_owners,
            stale_before,
            apply: options.apply,
            limit: cursor.limit as usize,
            deadline: options.deadline,
        }
        .run(position, processed > 0, &mut output.file_state)?;
        output.estimated_bytes += output.file_state.planned_size_bytes;
        output.reclaimed_bytes += output.file_state.removed_size_bytes;
    }
    if rows_pending || cursor.file_state.is_some() {
        let next = encode_cursor(&cursor)?;
        output.continuation_command = Some(command(&next, options.apply));
        output.next_cursor = Some(next);
    }
    if options.apply {
        checkpoint(&checkpoint_path, &cursor, Some(&output))?;
    }
    Ok(output)
}

fn process_run(
    run_id: &str,
    kind: &str,
    artifact_root: &Path,
    lifecycle_root: &Path,
    artifacts: Vec<crate::observation::ArtifactCleanupCandidateRecord>,
    output: &mut TerminalRunRetentionOutcome,
) -> Result<bool> {
    let summary = &mut output.artifact_cleanup;
    let mut paths = Vec::new();
    let mut blocked = false;
    for candidate in artifacts {
        let row = classify_persisted_artifact(&candidate, artifact_root, None)?;
        summary.inspected_count += 1;
        if row.action == "remove" {
            paths.push((
                persisted_artifact_path_from_record(artifact_root, &row.path),
                row.size_bytes,
            ));
        } else if row.exists {
            blocked = true;
            summary.blocker_count += 1;
            if summary.blockers.len() < 20 {
                summary.blockers.push(row);
            }
        }
    }
    if blocked {
        return Ok(false);
    }
    // Plan all owned paths before removing any, so a lifecycle blocker also
    // preserves the run's artifact bytes.
    let lifecycle = if kind == "agent-task" {
        let path = lifecycle_root.join(crate::paths::sanitize_path_segment(run_id));
        if let Some(metadata) = symlink_metadata_if_exists(&path)? {
            if !metadata.is_dir()
                || !fs::symlink_metadata(lifecycle_root).is_ok_and(|root| root.is_dir())
            {
                return Ok(false);
            }
            let size_bytes = measure_path(&path, PathUsageOptions::default())?
                .usage
                .logical_bytes;
            Some(TerminalRunLifecycleDirectory {
                run_id: run_id.to_string(),
                path,
                exists: true,
                size_bytes,
            })
        } else {
            None
        }
    } else {
        None
    };
    // Parents sort before their children, so overlapping artifact rows don't
    // report the same removed bytes twice. Revalidate safety at removal time.
    paths.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    for (path, bytes) in paths {
        summary.planned_record_count += 1;
        summary.planned_size_bytes += bytes;
        output.estimated_bytes += bytes;
        if !output.dry_run && remove_persisted_artifact_bytes(&path, artifact_root)? {
            summary.removed_path_count += 1;
            summary.removed_size_bytes += bytes;
            output.reclaimed_bytes += bytes;
        }
    }
    if let Some(directory) = lifecycle {
        output.estimated_bytes += directory.size_bytes;
        if !output.dry_run && remove_persisted_artifact_bytes(&directory.path, lifecycle_root)? {
            output.reclaimed_bytes += directory.size_bytes;
        }
        output.lifecycle_directories.push(directory);
    }
    Ok(true)
}
