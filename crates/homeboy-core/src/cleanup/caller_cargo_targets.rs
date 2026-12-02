//! Reclaim Cargo target directories Homeboy did not create (#19736).
//!
//! Agents and operators build with `CARGO_TARGET_DIR=<temp path>` for triage,
//! comparisons and candidate checks. Those directories carry Cargo's
//! `CACHEDIR.TAG` but no Homeboy lifecycle sidecar, so `shared-cargo-targets`
//! never sees them, and they sit outside any Git worktree, so `repo-artifacts`
//! never sees them either. One host accumulated ~54 GiB of them in a day.
//!
//! A directory is a caller-created target when it holds a Cargo `CACHEDIR.TAG`
//! plus a Cargo layout (`debug/`, `release/` or `.rustc_info.json`). The
//! user's home and XDG cache roots are scanned shallower and require the
//! stricter `CACHEDIR.TAG` + `.rustc_info.json` pair, because agents also park
//! targets there (`~/.cache/hb-verify-target`, `~/cal/target`). Discovery
//! is bounded in depth below each root and never descends into a Git worktree
//! (those targets belong to `repo-artifacts`) or a Homeboy-managed store
//! (owned by `shared-cargo-targets`). A target is reclaimable once it is idle
//! past the policy floor and no running process uses it: no process has it as
//! `CARGO_TARGET_DIR` and no Cargo build lock in it is held.
//!
//! Targets are processed in path order. Each candidate is measured and, under
//! `--apply`, removed before the next one is inspected, so a pass that reaches
//! its deadline keeps the bytes it already freed and its cursor resumes after
//! the last processed target.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use homeboy_engine_primitives::shell::quote_path;
use serde::Serialize;

use crate::Result;

/// Directory levels below a scratch root that discovery inspects.
const SCRATCH_MAX_DEPTH: usize = 4;
/// Directory levels below a user home or cache root that discovery inspects:
/// `~/hb-target`, `~/cal/target`, `~/.cache/hb-verify-target`.
const USER_MAX_DEPTH: usize = 2;
/// Marker every Cargo target dir carries, required under user roots.
const RUSTC_INFO_ENTRY: &str = ".rustc_info.json";
/// The standard cache-directory tag signature Cargo writes.
const CACHEDIR_TAG_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
/// Entries whose presence marks a Cargo target layout.
const CARGO_LAYOUT_ENTRIES: &[&str] = &["debug", "release", ".rustc_info.json"];
const INCLUDE_ARG: &str = "caller-cargo-targets";

const RETAINED_IN_USE: &str = "CARGO_TARGET_DIR of a running process";
const RETAINED_ACTIVE_BUILD: &str = "Cargo build lock held";
const RETAINED_IDLE_FLOOR: &str = "within idle floor";
const RETAINED_REGISTERED: &str = "registered caller-owned explicit target";

/// How deep discovery searches below a root and which markers identify a
/// target there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerCargoTargetRootScope {
    /// Temp and scratch roots: deep search, any Cargo layout.
    Scratch,
    /// The user's home and XDG cache dirs: shallow search that skips hidden
    /// entries, and only dirs with `CACHEDIR.TAG` plus `.rustc_info.json`.
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerCargoTargetRoot {
    pub path: PathBuf,
    pub scope: CallerCargoTargetRootScope,
}

impl CallerCargoTargetRoot {
    pub fn scratch(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            scope: CallerCargoTargetRootScope::Scratch,
        }
    }

    pub fn user(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            scope: CallerCargoTargetRootScope::User,
        }
    }

    fn max_depth(&self) -> usize {
        match self.scope {
            CallerCargoTargetRootScope::Scratch => SCRATCH_MAX_DEPTH,
            CallerCargoTargetRootScope::User => USER_MAX_DEPTH,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallerCargoTargetCleanupOptions {
    /// Roots searched for caller-created targets. Roots themselves are never
    /// candidates.
    pub roots: Vec<CallerCargoTargetRoot>,
    pub apply: bool,
    pub min_idle: Duration,
    /// Maximum targets inspected by one pass.
    pub limit: usize,
    /// Resume after this target path.
    pub cursor: Option<String>,
    pub now: SystemTime,
    pub deadline: Option<SystemTime>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CallerCargoTarget {
    pub path: String,
    pub size_bytes: u64,
    /// False when the deadline cut the measurement short; `size_bytes` is then
    /// a lower bound.
    pub size_complete: bool,
    pub idle_seconds: u64,
    pub removed: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CallerCargoTargetCleanupOutput {
    pub command: &'static str,
    pub mode: &'static str,
    pub roots: Vec<String>,
    pub min_idle_hours: u64,
    pub inventory_count: usize,
    pub inspected_count: usize,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub estimated_bytes: u64,
    pub reclaimed_bytes: u64,
    pub continuation_required: bool,
    pub time_budget_exhausted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub retained_by_reason: BTreeMap<String, usize>,
    pub candidates: Vec<CallerCargoTarget>,
}

/// The roots the sweep searches: the OS temp dir, Homeboy's runtime temp and
/// controller scratch roots, and the directories holding registered component
/// checkouts; plus, shallowly, the XDG cache dir and the user's home.
pub fn caller_cargo_target_roots() -> Vec<CallerCargoTargetRoot> {
    let mut roots = vec![CallerCargoTargetRoot::scratch(std::env::temp_dir())];
    if let Ok(runtime) = crate::engine::temp::runtime_tmp_root() {
        roots.push(CallerCargoTargetRoot::scratch(runtime));
    }
    if let Ok(data) = crate::paths::homeboy_data() {
        roots.push(CallerCargoTargetRoot::scratch(
            data.join("controller-scratch"),
        ));
    }
    if let Ok(components) = crate::component::registered_base() {
        roots.extend(components.into_iter().filter_map(|component| {
            Path::new(&component.local_path)
                .parent()
                .map(CallerCargoTargetRoot::scratch)
        }));
    }
    let home = non_empty_env_path("HOME");
    if let Some(cache) = non_empty_env_path("XDG_CACHE_HOME")
        .or_else(|| home.as_ref().map(|home| home.join(".cache")))
    {
        roots.push(CallerCargoTargetRoot::user(cache));
    }
    if let Some(home) = home {
        roots.push(CallerCargoTargetRoot::user(home));
    }
    roots
}

fn non_empty_env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn cleanup_caller_cargo_targets(
    options: CallerCargoTargetCleanupOptions,
) -> Result<CallerCargoTargetCleanupOutput> {
    let deadline = options.deadline.map(instant_deadline);
    let shared_root = super::shared_cargo_target_root()
        .ok()
        .map(|root| canonical(&root));
    let registered: BTreeSet<PathBuf> = shared_root
        .as_deref()
        .map(super::cargo_targets::registered_explicit_cargo_targets)
        .unwrap_or_default()
        .iter()
        .map(|path| canonical(path))
        .collect();
    let roots = unique_roots(&options.roots);
    let discovery = discover(&roots, shared_root.as_deref(), deadline);
    let in_use: Vec<PathBuf> = crate::process::live_environment_values("CARGO_TARGET_DIR")
        .iter()
        .filter(|value| !value.is_empty())
        .map(|value| canonical(Path::new(value)))
        .collect();
    let resume_after = options.cursor.as_deref().map(PathBuf::from);

    let mut retained_by_reason = BTreeMap::<String, usize>::new();
    let mut candidates = Vec::new();
    let mut inspected_count = 0;
    let mut last_processed = None;
    let mut has_more = !discovery.complete;
    let mut time_budget_exhausted = !discovery.complete;
    for target in &discovery.targets {
        if resume_after.as_ref().is_some_and(|after| target <= after) {
            continue;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            has_more = true;
            time_budget_exhausted = true;
            break;
        }
        if inspected_count == options.limit {
            has_more = true;
            break;
        }
        inspected_count += 1;
        let idle = idle_for(target, options.now);
        let retained = if registered.contains(target) {
            Some(RETAINED_REGISTERED)
        } else if used_by_process(target, &in_use) {
            Some(RETAINED_IN_USE)
        } else if super::cargo_target_lock_is_held(target) {
            Some(RETAINED_ACTIVE_BUILD)
        } else if idle.is_none_or(|idle| idle < options.min_idle) {
            Some(RETAINED_IDLE_FLOOR)
        } else {
            None
        };
        if let Some(reason) = retained {
            *retained_by_reason.entry(reason.to_string()).or_default() += 1;
            last_processed = Some(target.clone());
            continue;
        }
        let measured = super::path_usage::measure_path(
            target,
            super::path_usage::PathUsageOptions {
                deadline,
                allow_first_step: true,
                ignore_errors: true,
                ..Default::default()
            },
        )?;
        let size_complete = measured.pending.is_empty();
        let mut candidate = CallerCargoTarget {
            path: target.display().to_string(),
            size_bytes: measured.usage.logical_bytes,
            size_complete,
            idle_seconds: idle.unwrap_or_default().as_secs(),
            removed: false,
        };
        if options.apply {
            // Revalidate the build lock at the destructive boundary: a build
            // may have started while the target was measured.
            if super::cargo_target_lock_is_held(target) {
                *retained_by_reason
                    .entry(RETAINED_ACTIVE_BUILD.to_string())
                    .or_default() += 1;
                last_processed = Some(target.clone());
                continue;
            }
            match fs::remove_dir_all(target) {
                Ok(()) => candidate.removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    *retained_by_reason
                        .entry(format!("removal failed: {error}"))
                        .or_default() += 1;
                    last_processed = Some(target.clone());
                    continue;
                }
            }
        }
        candidates.push(candidate);
        last_processed = Some(target.clone());
        if !size_complete {
            // The deadline interrupted the measurement. The target is
            // processed, so the cursor still advances past it.
            has_more = true;
            time_budget_exhausted = true;
            break;
        }
    }

    let next_cursor = has_more
        .then(|| {
            last_processed
                .or(resume_after)
                .map(|path| path.display().to_string())
        })
        .flatten();
    let next_command = has_more.then(|| {
        let apply = if options.apply { " --apply" } else { "" };
        match &next_cursor {
            Some(cursor) => format!(
                "homeboy cleanup --include {INCLUDE_ARG}{apply} --cursor {}",
                quote_path(cursor)
            ),
            None => format!("homeboy cleanup --include {INCLUDE_ARG}{apply}"),
        }
    });
    let estimated_bytes = candidates.iter().map(|target| target.size_bytes).sum();
    let reclaimed_bytes = candidates
        .iter()
        .filter(|target| target.removed)
        .map(|target| target.size_bytes)
        .sum();
    Ok(CallerCargoTargetCleanupOutput {
        command: "cleanup.caller_cargo_targets",
        mode: if options.apply { "apply" } else { "dry_run" },
        roots: roots
            .iter()
            .map(|root| root.path.display().to_string())
            .collect(),
        min_idle_hours: options.min_idle.as_secs() / 3600,
        inventory_count: discovery.targets.len(),
        inspected_count,
        candidate_count: candidates.len(),
        applied_count: candidates.iter().filter(|target| target.removed).count(),
        skipped_count: retained_by_reason.values().sum(),
        estimated_bytes,
        reclaimed_bytes,
        continuation_required: has_more,
        time_budget_exhausted,
        next_cursor,
        next_command,
        retained_by_reason,
        candidates,
    })
}

struct Discovery {
    targets: BTreeSet<PathBuf>,
    complete: bool,
}

/// Find caller-created Cargo targets below `roots`, bounded in depth.
fn discover(
    roots: &[CallerCargoTargetRoot],
    shared_root: Option<&Path>,
    deadline: Option<Instant>,
) -> Discovery {
    let mut targets = BTreeSet::new();
    for root in roots {
        if inside_git_worktree(&root.path) {
            continue;
        }
        let user = root.scope == CallerCargoTargetRootScope::User;
        let mut pending = vec![(root.path.clone(), 0usize)];
        while let Some((dir, depth)) = pending.pop() {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Discovery {
                    targets,
                    complete: false,
                };
            }
            if shared_root.is_some_and(|shared| dir.starts_with(shared)) {
                continue;
            }
            if depth > 0 {
                if is_caller_cargo_target(&dir, root.scope) {
                    targets.insert(dir);
                    continue;
                }
                if fs::symlink_metadata(dir.join(".git")).is_ok() {
                    continue;
                }
            }
            if depth == root.max_depth() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if user && entry.file_name().to_string_lossy().starts_with('.') {
                    // Tool state (`~/.cargo`, `~/.rustup`, ...); the XDG
                    // cache dir is its own root.
                    continue;
                }
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    pending.push((entry.path(), depth + 1));
                }
            }
        }
    }
    Discovery {
        targets,
        complete: true,
    }
}

/// A Cargo `CACHEDIR.TAG` plus a Cargo layout (under user roots, strictly
/// `.rustc_info.json`), and no Homeboy lifecycle sidecar.
fn is_caller_cargo_target(dir: &Path, scope: CallerCargoTargetRootScope) -> bool {
    let tagged = fs::read_to_string(dir.join("CACHEDIR.TAG")).is_ok_and(|tag| {
        tag.lines()
            .any(|line| line.trim() == CACHEDIR_TAG_SIGNATURE)
    });
    let layout = match scope {
        CallerCargoTargetRootScope::Scratch => CARGO_LAYOUT_ENTRIES,
        CallerCargoTargetRootScope::User => &[RUSTC_INFO_ENTRY],
    };
    tagged
        && layout
            .iter()
            .any(|entry| fs::symlink_metadata(dir.join(entry)).is_ok())
        && !super::cargo_targets::is_homeboy_cargo_store(dir)
}

fn inside_git_worktree(path: &Path) -> bool {
    path.ancestors()
        .any(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())
}

/// Time since the newest modification among the target, its top-level
/// entries, and each profile's `.fingerprint` directory.
fn idle_for(target: &Path, now: SystemTime) -> Option<Duration> {
    let modified = |path: &Path| {
        fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let mut newest = modified(target);
    for entry in fs::read_dir(target).ok()?.flatten() {
        let path = entry.path();
        newest = newest.max(modified(&path));
        newest = newest.max(modified(&path.join(".fingerprint")));
    }
    Some(now.duration_since(newest?).unwrap_or_default())
}

fn used_by_process(target: &Path, in_use: &[PathBuf]) -> bool {
    in_use.iter().any(|path| path.starts_with(target))
}

/// Existing roots, canonicalized; a path listed twice keeps its first scope.
fn unique_roots(roots: &[CallerCargoTargetRoot]) -> Vec<CallerCargoTargetRoot> {
    let mut unique: Vec<CallerCargoTargetRoot> = Vec::new();
    for root in roots.iter().filter(|root| root.path.is_dir()) {
        let path = canonical(&root.path);
        if !unique.iter().any(|seen| seen.path == path) {
            unique.push(CallerCargoTargetRoot {
                path,
                scope: root.scope,
            });
        }
    }
    unique
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn instant_deadline(deadline: SystemTime) -> Instant {
    let remaining = deadline
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO);
    Instant::now()
        .checked_add(remaining)
        .unwrap_or_else(Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path: &Path) {
        fs::create_dir_all(path.join("debug/.fingerprint")).unwrap();
        fs::write(
            path.join("CACHEDIR.TAG"),
            format!("{CACHEDIR_TAG_SIGNATURE}\n# This file is a cache directory tag created by cargo.\n"),
        )
        .unwrap();
        fs::write(path.join("debug/app"), vec![1u8; 4096]).unwrap();
    }

    fn options(root: &Path, apply: bool) -> CallerCargoTargetCleanupOptions {
        CallerCargoTargetCleanupOptions {
            roots: vec![CallerCargoTargetRoot::scratch(root)],
            apply,
            min_idle: Duration::from_secs(3600),
            limit: usize::MAX,
            cursor: None,
            now: SystemTime::now() + Duration::from_secs(7200),
            deadline: None,
        }
    }

    /// A process whose `CARGO_TARGET_DIR` names the target keeps it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_cargo_target_dir_keeps_the_target() {
        let root = tempfile::tempdir().unwrap();
        let used = root.path().join("used");
        target(&used);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .env("CARGO_TARGET_DIR", &used)
            .spawn()
            .unwrap();
        let output = cleanup_caller_cargo_targets(options(root.path(), true)).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(output.candidate_count, 0, "{output:#?}");
        assert_eq!(output.retained_by_reason.get(RETAINED_IN_USE), Some(&1));
        assert!(used.exists());
    }

    /// A deadline-bounded pass processes one target at a time and its cursor
    /// advances, so following it removes every idle target.
    #[test]
    fn a_limited_pass_keeps_its_bytes_and_its_cursor_advances() {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            target(&root.path().join(name));
        }
        let mut cursor = None;
        let mut reclaimed = 0;
        for _ in 0..3 {
            let output = cleanup_caller_cargo_targets(CallerCargoTargetCleanupOptions {
                limit: 1,
                cursor: cursor.clone(),
                ..options(root.path(), true)
            })
            .unwrap();
            assert_eq!(output.applied_count, 1, "{output:#?}");
            reclaimed += output.reclaimed_bytes;
            assert_ne!(output.next_cursor, cursor);
            cursor = output.next_cursor;
        }
        assert!(reclaimed >= 3 * 4096);
        for name in ["a", "b", "c"] {
            assert!(!root.path().join(name).exists());
        }
    }

    fn user_target(path: &Path) {
        target(path);
        fs::write(path.join(RUSTC_INFO_ENTRY), "{}").unwrap();
    }

    /// The default roots include the XDG cache dir and the user's home, so
    /// targets agents park there (#19736 follow-up) are found.
    #[test]
    fn default_roots_include_the_xdg_cache_and_home() {
        crate::test_support::with_isolated_home(|home| {
            let roots = caller_cargo_target_roots();
            let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
            for expected in [Some(home.path().to_path_buf()), cache] {
                let expected = expected.expect("isolated cache home");
                assert!(
                    roots.contains(&CallerCargoTargetRoot::user(&expected)),
                    "{} missing from {roots:#?}",
                    expected.display()
                );
            }
        });
    }

    /// Under user roots discovery is shallow, skips hidden tool dirs, and
    /// requires `CACHEDIR.TAG` plus `.rustc_info.json`; idle targets are
    /// removed and fresh ones keep the idle floor.
    #[test]
    fn user_roots_reclaim_idle_cache_and_home_scratch_targets() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join(".cache");
        let cached = cache.join("hb-verify-target");
        let scratch = home.path().join("cal/target");
        let top_level = home.path().join("hb-rss-target");
        let hidden = home.path().join(".cargo/target");
        let too_deep = home.path().join("a/b/target");
        let no_rustc_info = home.path().join("profiling/target");
        for dir in [&cached, &scratch, &top_level, &hidden, &too_deep] {
            user_target(dir);
        }
        target(&no_rustc_info);

        let roots = vec![
            CallerCargoTargetRoot::user(&cache),
            CallerCargoTargetRoot::user(home.path()),
        ];
        let fresh = cleanup_caller_cargo_targets(CallerCargoTargetCleanupOptions {
            roots: roots.clone(),
            now: SystemTime::now(),
            ..options(home.path(), true)
        })
        .unwrap();
        assert_eq!(fresh.candidate_count, 0, "{fresh:#?}");
        assert_eq!(fresh.retained_by_reason.get(RETAINED_IDLE_FLOOR), Some(&3));

        let output = cleanup_caller_cargo_targets(CallerCargoTargetCleanupOptions {
            roots,
            ..options(home.path(), true)
        })
        .unwrap();
        let mut removed: Vec<PathBuf> = output
            .candidates
            .iter()
            .filter(|candidate| candidate.removed)
            .map(|candidate| PathBuf::from(&candidate.path))
            .collect();
        removed.sort();
        let mut expected: Vec<PathBuf> = [&cached, &scratch, &top_level]
            .iter()
            .map(|path| canonical(path))
            .collect();
        expected.sort();
        assert_eq!(removed, expected, "{output:#?}");
        for kept in [&hidden, &too_deep, &no_rustc_info] {
            assert!(kept.exists(), "{} should be kept", kept.display());
        }
    }
}
