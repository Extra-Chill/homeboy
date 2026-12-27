//! Bounded inventory of Cook baseline worktrees on the artifact volume.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use homeboy::agents::agent_task_lifecycle::{live_cook_baseline_paths, AgentTaskLifecycleStore};
use homeboy::core::worktree::cook_baselines::{
    cook_baseline_checkout, inspect_cook_baseline, is_cook_baseline, COOK_BASELINE_DIR,
};
use homeboy::core::{Error, Result};
use homeboy_engine_primitives::shell::shell_arg;
use serde::Serialize;

use super::{
    category_from_output, CleanupCategoryMetrics, CleanupInventoryCategory, COOK_BASELINES_METADATA,
};

// The same floor covers the window before either kind of linked checkout
// has an observable owner.
const MIN_IDLE: Duration =
    Duration::from_secs(homeboy::core::cleanup::UNRECORDED_WORKTREE_MIN_IDLE_HOURS * 3600);

#[derive(Default, Serialize)]
struct BaselinePage {
    candidates: Vec<BaselineCandidate>,
    applied: Vec<BaselineCandidate>,
    skipped: Vec<BaselineSkip>,
    next_cursor: Option<String>,
}

#[derive(Clone, Serialize)]
struct BaselineCandidate {
    path: PathBuf,
    estimated_bytes: u64,
}

#[derive(Serialize)]
struct BaselineSkip {
    path: PathBuf,
    reason: String,
}

pub(super) fn category(
    apply: bool,
    limit: usize,
    cursor: Option<&str>,
    deadline: Option<SystemTime>,
) -> Result<CleanupInventoryCategory> {
    let deadline = deadline
        .map(|end| Instant::now() + end.duration_since(SystemTime::now()).unwrap_or_default());
    let expired = || deadline.is_some_and(|end| Instant::now() >= end);
    let root = homeboy::core::artifacts::root()?.join(COOK_BASELINE_DIR);
    let paths = discover(&root)?;
    let mut page = BaselinePage::default();
    let mut last = cursor.unwrap_or_default().to_owned();
    let mut timed_out = false;
    if !paths.is_empty() {
        let store = AgentTaskLifecycleStore::from_environment()?;
        let owned = live_cook_baseline_paths(&store)?;
        let mut remaining = paths
            .into_iter()
            .filter(|path| cursor.is_none_or(|after| path.as_str() > after));
        for (index, path) in remaining.by_ref().take(limit).enumerate() {
            if expired() {
                timed_out = true;
                break;
            }
            // If even the first admitted entry cannot finish in a page, let
            // later entries have a turn. A fresh walk retries this checkout.
            if index == 0 {
                last.clone_from(&path);
            }
            let checkout = PathBuf::from(&path);
            eprintln!("Inspecting Cook baseline {}", checkout.display());
            let inspected = if owned
                .iter()
                .any(|workspace| workspace.starts_with(&checkout))
            {
                Ok(Err("live_cook_or_run"))
            } else {
                inspect_cook_baseline(&checkout, Some(MIN_IDLE), deadline)
            };
            if expired() {
                timed_out = true;
                break;
            }
            let skipped = match inspected {
                Ok(Ok(baseline)) => {
                    let candidate = BaselineCandidate {
                        path: checkout.clone(),
                        // An interrupted walk is a lower bound. Leave time
                        // for Git instead of restarting that walk forever.
                        estimated_bytes: baseline.estimated_bytes(deadline.map(|end| {
                            let now = Instant::now();
                            now + end.saturating_duration_since(now) / 2
                        })),
                    };
                    // Don't pass an expired budget into Git and mark the path
                    // processed without attempting the removal.
                    if apply && expired() {
                        timed_out = true;
                        break;
                    }
                    page.candidates.push(candidate.clone());
                    if apply {
                        match baseline.remove(deadline) {
                            Ok(()) => {
                                page.applied.push(candidate);
                                None
                            }
                            Err(_) if expired() => {
                                timed_out = true;
                                break;
                            }
                            Err(error) => Some(error.message),
                        }
                    } else {
                        None
                    }
                }
                Ok(Err(reason)) => Some(reason.to_owned()),
                Err(error) => Some(error.message),
            };
            if let Some(reason) = skipped {
                page.skipped.push(BaselineSkip {
                    path: checkout,
                    reason,
                });
            }
            last = path;
        }
        if timed_out || remaining.next().is_some() {
            page.next_cursor = Some(last);
        }
    }
    let next = page.next_cursor.clone();
    let mut row = category_from_output(
        COOK_BASELINES_METADATA,
        apply,
        CleanupCategoryMetrics {
            candidate_count: page.candidates.len(),
            applied_count: page.applied.len(),
            skipped_count: page.skipped.len(),
            estimated_bytes: page.candidates.iter().map(|row| row.estimated_bytes).sum(),
            reclaimed_bytes: page.applied.iter().map(|row| row.estimated_bytes).sum(),
        },
        page,
    )?;
    if let Some(next) = next {
        row.inventory_completeness = "partial".into();
        if timed_out {
            row.outcome = super::CLEANUP_CATEGORY_OUTCOME_TIMED_OUT.into();
        }
        row.continuation_command = format!(
            "{} --limit {limit} --cursor {}",
            row.canonical_cleanup_command,
            shell_arg(&next)
        );
    }
    Ok(row)
}

fn discover(root: &Path) -> Result<Vec<String>> {
    let io = |error: std::io::Error| {
        Error::internal_io(error.to_string(), Some(root.display().to_string()))
    };
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io(error)),
    };
    let root = root.canonicalize().map_err(io)?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io)?;
        if !entry.file_type().map_err(io)?.is_dir() {
            continue;
        }
        let Some(path) = cook_baseline_checkout(&root.join(entry.file_name())) else {
            continue;
        };
        if path.is_dir() && is_cook_baseline(&root, &path) {
            paths.extend(path.to_str().map(str::to_owned));
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use homeboy::test_support::{with_isolated_home, EnvVarGuard};

    #[test]
    fn a_slow_first_cook_baseline_does_not_hold_the_cursor() {
        with_isolated_home(|temp| {
            let root = homeboy::core::artifacts::root()
                .unwrap()
                .join(COOK_BASELINE_DIR);
            let slow = root.join("baseline-a");
            let next = root.join("baseline-b");
            fs::create_dir_all(&slow).unwrap();
            fs::create_dir_all(&next).unwrap();
            // Block the first Git inspection until the category's deadline kills it.
            homeboy_test_support::write_executable(
                &temp.path().join("git"),
                "#!/bin/sh\ncase \"$PWD\" in\n  */baseline-a) touch inspected; exec sleep 60;;\nesac\nexit 1\n",
                0o755,
            )
            .unwrap();
            let path = std::env::var_os("PATH").unwrap_or_default();
            let path = std::env::join_paths(
                std::iter::once(temp.path().to_owned()).chain(std::env::split_paths(&path)),
            )
            .unwrap();
            let _git = EnvVarGuard::set("PATH", path);

            let first = category(
                true,
                2,
                None,
                Some(SystemTime::now() + Duration::from_secs(2)),
            )
            .unwrap();
            assert!(slow.join("inspected").exists());
            assert_eq!(
                first.outcome,
                super::super::CLEANUP_CATEGORY_OUTCOME_TIMED_OUT
            );
            let cursor = first.output["next_cursor"].as_str().unwrap();
            assert_eq!(Path::new(cursor), slow.canonicalize().unwrap());
            assert_eq!(first.applied_count, 0);

            let resumed = category(true, 2, Some(cursor), None).unwrap();
            assert_eq!(
                resumed.output["skipped"][0]["path"],
                next.canonicalize().unwrap().to_str().unwrap()
            );
            assert!(resumed.output["next_cursor"].is_null());
        });
    }
}
