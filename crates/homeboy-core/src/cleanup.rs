use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use homeboy_engine_primitives::fs_index_lock::{FsIndexLock, FsIndexLockConfig};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::error::{ActionSafety, CapacityReserveDetails, ExecutableAction};
use crate::observation::disk_budget::disk_budget;
use crate::resource_cleanup_intent::ResourceCleanupIntent;
use crate::{git, Error, Result};

mod cargo_targets;
pub use cargo_targets::{
    acquire_gate_cargo_target, acquire_isolated_cargo_target, acquire_managed_cargo_target,
    acquire_managed_cargo_target_for_environment, acquire_managed_cargo_target_with_compatibility,
    acquire_shared_cargo_target, cargo_target_compatibility, cleanup_shared_cargo_targets,
    shared_cargo_target_inventory, shared_cargo_target_root, shared_cargo_target_storage_status,
    CargoTargetCleanupOptions, CargoTargetCleanupOutput, CargoTargetCompatibility,
    CargoTargetStorageStatus, ManagedCargoTarget, SharedCargoTargetLease,
};
mod caller_cargo_targets;
pub use caller_cargo_targets::{
    caller_cargo_target_roots, cleanup_caller_cargo_targets, CallerCargoTarget,
    CallerCargoTargetCleanupOptions, CallerCargoTargetCleanupOutput,
};
mod checkout_trees;
pub use checkout_trees::{
    checkout_trees, inspect_checkout_tree, remove_checkout_tree, CheckoutTree,
    CheckoutTreeInspection, CheckoutTreeRemoval, CheckoutTrees, RetainedCheckoutTree,
};
mod automatic_retention;
pub use automatic_retention::{
    begin_automatic_retention_pass, run_automatic_cargo_retention,
    run_automatic_runtime_temp_retention, AutomaticRetentionKind, AutomaticRetentionOutput,
    AutomaticRetentionPass, RuntimeTempRetentionOutput, AUTOMATIC_RETENTION_NAMESPACE,
};
pub mod degraded;
pub use degraded::{
    degraded_cleanup, observation_store_availability, DegradedCleanupCategory,
    DegradedCleanupOptions, DegradedCleanupOutcome, StoreAvailability,
    STORE_INDEPENDENT_CLEANUP_CATEGORIES,
};
mod extension_declarations;
mod external_storage;
pub use external_storage::{
    cleanup_external_storage_from_extensions, cleanup_external_storage_with_providers,
    ExternalStorageCleanupOptions, ExternalStorageCleanupOutput,
    ExternalStorageUnsatisfiedContract,
};
pub mod leaked_test_homes;
pub use leaked_test_homes::{
    cleanup_leaked_test_homes, effective_temp_roots, owned_test_tempdir_prefix,
    test_tempdir_owner_pid, LeakedTestHome, LeakedTestHomeCleanupOptions,
    LeakedTestHomeCleanupOutput, LeakedTestHomeRoot, LeakedTestHomeVerdict, TEST_TEMPDIR_PREFIX,
};
mod policy;
pub use policy::{
    cleanup_policy_from_retention, resolve_cleanup_policy, CleanupPolicy, CleanupPolicyOverrides,
    CALLER_CARGO_TARGET_MIN_IDLE_HOURS, CLEANUP_POLICY_SCHEMA, LEAKED_TEST_HOME_MAX_TOTAL_BYTES,
    LEAKED_TEST_HOME_MIN_AGE_HOURS, RUNNER_MIN_AGE_HOURS, RUNNER_WORKSPACE_APPLY_PASSES,
    RUNNER_WORKSPACE_DRY_RUN_PASSES, RUNNER_WORKSPACE_PAGE_LIMIT,
    UNRECORDED_WORKTREE_MIN_IDLE_HOURS,
};
pub mod release_artifacts;
pub use release_artifacts::{
    cleanup_release_artifacts, measure_release_version, ReleaseArtifactCleanupOptions,
    ReleaseArtifactCleanupOutput, ReleaseArtifactRepo, ReleaseArtifactVersion, ReleaseVersionUsage,
    RELEASE_ARTIFACT_MIN_AGE_HOURS, RELEASE_ARTIFACT_STORE,
};
mod data_root_reclaim;
mod self_artifacts;

use extension_declarations::extension_artifact_declarations;
#[cfg(test)]
use self_artifacts::validate_homeboy_manifest_dir;
use self_artifacts::{homeboy_source_checkout, self_temp_artifact_candidates};

const ARTIFACT_DIR_REMOVE_ATTEMPTS: usize = 3;
const ARTIFACT_DIR_REMOVE_RETRY_DELAY: Duration = Duration::from_millis(50);
const BUILTIN_ARTIFACT_PATHS: &[(&str, &str)] =
    &[("target", "rust_target"), (".cargo-target", "rust_target")];
const SECONDS_PER_DAY: u64 = 86_400;
const AUTOMATIC_ARTIFACT_RETENTION_LOCK_FILE: &str = "automatic-artifact-retention.lock";
const USAGE_MEASURED: &str = "measured";
const USAGE_NOT_MEASURED_PRESSURE: &str = "not_measured_pressure";
const AUTOMATIC_ARTIFACT_RETENTION_LOCK: FsIndexLockConfig = FsIndexLockConfig {
    name: AUTOMATIC_ARTIFACT_RETENTION_LOCK_FILE,
    stale_after: Duration::ZERO,
    attempts: 1,
    sleep: Duration::ZERO,
    subject: "automatic artifact retention",
};

// Retain an in-process gate as well as the mkdir-based ownership directory,
// which keeps same-process callers and independent processes single-flight.
static AUTOMATIC_ARTIFACT_RETENTION_ADMISSION: OnceLock<Mutex<()>> = OnceLock::new();

/// Artifact class emitted by built-in and repository-declared build outputs.
const LEGACY_ARTIFACT_CATEGORY: &str = "build_output";

/// Liveness of the checkout an artifact belongs to.
const LIVENESS_ACTIVE: &str = "active_task_worktree";
/// A build currently owns the target directory, whether or not Homeboy manages
/// the checkout. Registry state cannot see this (#9481).
const LIVENESS_ACTIVE_BUILD: &str = "active_build";
const LIVENESS_IDLE: &str = "idle";
const LIVENESS_UNKNOWN: &str = "unknown";

/// What the checkout needs before it is usable again once the artifact is gone.
const READINESS_REHYDRATION_REQUIRED: &str = "rehydration_required";
const READINESS_REBUILD_ON_DEMAND: &str = "rebuild_on_demand";

/// Homeboy's own scratch build output: never a registered task worktree, and
/// always rebuilt by the next build rather than reinstalled.
pub(crate) const SELF_TEMP_ARTIFACT_CATEGORY: &str = LEGACY_ARTIFACT_CATEGORY;
pub(crate) const SELF_TEMP_ARTIFACT_LIVENESS: &str = LIVENESS_IDLE;
pub(crate) const SELF_TEMP_ARTIFACT_READINESS: &str = READINESS_REBUILD_ON_DEMAND;

#[derive(Debug, Clone, Default)]
pub struct ArtifactCleanupOptions {
    pub path: Option<PathBuf>,
    /// The checkout set inspected by this invocation. Exact checkout is the
    /// safe default for a destructive path-scoped command; repository-wide
    /// discovery is an explicit operator choice.
    pub scope: ArtifactCleanupScope,
    pub apply: bool,
    pub self_artifacts: bool,
    pub temp_roots: Vec<PathBuf>,
    pub sort: ArtifactCleanupSort,
    pub limit: Option<usize>,
    /// The next repository worktree to inspect from a previous bounded pass.
    pub cursor: Option<ArtifactCleanupCursor>,
    /// Only reclaim artifacts from worktrees whose branch is already merged
    /// into its upstream (ancestor or patch-equivalent / squash-merged). This
    /// keeps in-progress cooks' build dirs intact while reclaiming the large
    /// `target/` dirs left behind by merged worktrees.
    pub merged_only: bool,
    /// Require artifacts to be untouched for at least this many days. Composes
    /// with any age floor an extension declaration sets; the stricter wins.
    pub min_age_days: Option<u64>,
    /// Reclaim extension-declared artifacts even from checkouts registered as
    /// active task worktrees. Those declarations are protected by default
    /// because removing an install tree makes a live checkout unusable until it
    /// is rehydrated.
    pub include_active_worktrees: bool,
    /// Wall-clock budget for scanning and reclaiming. When the budget is spent
    /// the scan stops at a worktree boundary and returns what it has already
    /// reclaimed, rather than being killed mid-scan.
    ///
    /// Without this, a caller that imposes its own deadline — the `cleanup`
    /// aggregate's per-category wall — could only terminate an unbounded scan,
    /// discarding every byte it had reclaimed and reporting zero progress
    /// forever on a workspace too large to inventory inside that wall (#12727).
    pub max_scan_duration: Option<Duration>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactCleanupScope {
    #[default]
    ExactCheckout,
    RepositoryWorktrees,
}

#[derive(Clone, Copy)]
struct AutomaticArtifactRetentionPolicy {
    min_age_days: u64,
    reserve_bytes: u64,
}

#[derive(Clone, Copy, Default)]
struct ArtifactInventoryBounds {
    deadline: Option<Instant>,
    inspection_limit: Option<usize>,
    measurement_step_limit: Option<usize>,
    automatic_policy: Option<AutomaticArtifactRetentionPolicy>,
}

/// A validated traversal checkpoint for repository-wide artifact inventory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactCleanupCursor {
    pub root: String,
    pub worktree: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_relative_path: Option<String>,
    /// Opaque reference to the repository-bound recursive measurement state.
    /// The frontier itself stays in durable cleanup state so broad trees do not
    /// turn a continuation command into an oversized argv payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_checksum: Option<String>,
    pub merged_only: bool,
    pub min_age_days: Option<u64>,
    pub include_active_worktrees: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ArtifactMeasurementCursor {
    /// Paths are relative to the declared artifact root and are produced only
    /// by the no-follow walker below.
    pending_paths: Vec<String>,
    logical_bytes: u64,
    allocated_bytes: u64,
    newest_modified_unix_seconds: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ArtifactMeasurementCheckpoint {
    root: String,
    worktree: String,
    relative_path: String,
    measurement: ArtifactMeasurementCursor,
}

struct LoadedArtifactMeasurementCheckpoint {
    path: PathBuf,
    measurement: ArtifactMeasurementCursor,
}

pub fn parse_artifact_cleanup_cursor(value: &str) -> Result<ArtifactCleanupCursor> {
    serde_json::from_str(value).map_err(|error| {
        Error::validation_invalid_argument(
            "cursor",
            format!("invalid artifact cleanup cursor: {error}"),
            None,
            None,
        )
    })
}

/// Reclaim idle, reconstructable worktree artifacts and Homeboy's own
/// data-root bytes before managed work writes into `roots`, then require the
/// configured `retention.reconstructable_artifact_reserve_bytes` to remain
/// free after the operation's `estimated_allocation_bytes`, when known.
///
/// This deliberately delegates removal to the existing automatic owners: their
/// registry and process liveness checks remain the only authority for deciding
/// whether bytes are safe to remove. An unmeasurable filesystem is not
/// rejected; that is distinct from a measured reserve breach.
pub fn admit_reconstructable_artifact_work(
    roots: Vec<PathBuf>,
    estimated_allocation_bytes: Option<u64>,
) -> Result<()> {
    let data_root = homeboy_paths::homeboy_data()?;
    admit_reconstructable_artifact_work_in_root(&data_root, roots, estimated_allocation_bytes)
}

/// Read-only counterpart to worktree capacity admission, using the same probe
/// and configured reserve as the admission path.
pub fn reconstructable_artifact_capacity_preview(root: &Path) -> serde_json::Value {
    let retention = crate::defaults::load_config().retention;
    let probe_root = capacity_probe_root(root);
    let budget = disk_budget(
        &probe_root,
        "managed worktree",
        "worktree capacity is not measurable on this platform",
    );
    let reserve_bytes = retention.reconstructable_artifact_reserve_bytes;
    let available_bytes = budget.available_bytes;
    let shortfall_bytes = available_bytes.map(|available| reserve_bytes.saturating_sub(available));
    let state = match (available_bytes, shortfall_bytes) {
        (Some(_), Some(0)) => "available",
        (Some(_), Some(_)) => "shortfall",
        _ => "unknown",
    };
    serde_json::json!({
        "schema": "homeboy/worktree-capacity-preview/v1",
        "state": state,
        "path": root,
        "probe_path": probe_root,
        "available_bytes": available_bytes,
        "reserved_bytes": reserve_bytes,
        "shortfall_bytes": shortfall_bytes,
    })
}

/// Estimate the bytes a plain `git worktree add` checkout of `repository`'s
/// HEAD tree allocates on the controller filesystem.
///
/// A Lab-placed Cook's controller allocation is exactly this checkout — the
/// provider attempt and deterministic gates run on the admitted runner, so no
/// dependency hydration or build output lands in the controller worktree
/// (#16149). Each tracked blob is rounded up to a filesystem block, plus a
/// fixed allowance for the worktree's git administrative files (index,
/// per-worktree refs and logs, checkout temp files).
///
/// Returns `None` when `repository` has no readable HEAD tree; callers keep
/// their reserve-based admission for that case.
pub fn estimated_checkout_allocation_bytes(repository: &Path) -> Option<u64> {
    const BLOCK_BYTES: u64 = 4096;
    const WORKTREE_METADATA_ALLOWANCE_BYTES: u64 = 64 * 1024 * 1024;
    let output = crate::git::run_git_output(
        repository.as_ref(),
        &["ls-tree", "-r", "-l", "--full-tree", "HEAD"],
        "git",
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let mut total: u64 = 0;
    for line in listing.lines() {
        // `<mode> SP <type> SP <object> SP <size> TAB <path>`; size is `-`
        // for non-blob entries such as submodule commits.
        let metadata = line.split('\t').next().unwrap_or(line);
        let Some(size) = metadata.split_whitespace().nth(3) else {
            continue;
        };
        let Ok(bytes) = size.parse::<u64>() else {
            continue;
        };
        total = total.saturating_add(
            bytes
                .div_ceil(BLOCK_BYTES)
                .max(1)
                .saturating_mul(BLOCK_BYTES),
        );
    }
    Some(total.saturating_add(WORKTREE_METADATA_ALLOWANCE_BYTES))
}

/// Use the target filesystem for missing worktrees by probing the nearest
/// existing ancestor. Both preview and execution admission use this resolver.
fn capacity_probe_root(path: &Path) -> PathBuf {
    let mut root = path;
    while !root.exists() {
        let Some(parent) = root.parent() else { break };
        root = parent;
    }
    root.to_path_buf()
}

/// [`admit_reconstructable_artifact_work`] against an explicitly injected data
/// root, which is where the cross-process retention lock lives and whose
/// holdings a refusal reports.
pub fn admit_reconstructable_artifact_work_in_root(
    data_root: &Path,
    roots: Vec<PathBuf>,
    estimated_allocation_bytes: Option<u64>,
) -> Result<()> {
    let retention = crate::defaults::load_config().retention;
    let roots = existing_unique_roots(roots);
    let reserve_bytes = retention.reconstructable_artifact_reserve_bytes;
    if roots.is_empty() || reserve_bytes == 0 {
        return Ok(());
    }
    // Free space after the operation must stay at or above the configured
    // reserve: `available - estimate >= reserve`.
    let required_bytes = reserve_bytes.saturating_add(estimated_allocation_bytes.unwrap_or(0));

    let pressured: Vec<_> = roots
        .iter()
        .filter(|root| below_reconstructable_reserve(root, required_bytes))
        .collect();
    if pressured.is_empty() {
        return Ok(());
    }

    // A busy owner is not treated as success: every caller still measures below
    // and deterministically admits or refuses from the current filesystem facts.
    // Both passes share one automatic-retention budget.
    let deadline = automatic_retention_deadline(&retention);
    let repository_roots = existing_unique_roots(
        roots
            .iter()
            .filter_map(|root| git_root(root).ok())
            .collect(),
    );
    if !repository_roots.is_empty() {
        let _ = try_run_automatic_artifact_retention_with_config(
            data_root,
            &repository_roots,
            &retention,
            deadline,
            None,
        )?;
    }
    // Homeboy's own reconstructable data is reclaimable whether or not the
    // work root is inside a Git repository (#20404).
    data_root_reclaim::reclaim_data_root(&retention, deadline);

    for root in pressured {
        let budget = disk_budget(
            &capacity_probe_root(root),
            "managed worktree",
            "worktree capacity is not measurable on this platform",
        );
        if let Some(available_bytes) = budget
            .available_bytes
            .filter(|available| *available < required_bytes)
        {
            return Err(reconstructable_admission_error(
                root,
                ReserveShortfall {
                    available_bytes,
                    reserve_bytes,
                    estimated_allocation_bytes,
                },
                data_root,
            ));
        }
    }
    Ok(())
}

/// The measured facts behind one reconstructable-artifact refusal.
struct ReserveShortfall {
    available_bytes: u64,
    /// The configured reserve this gate enforces, unscaled.
    reserve_bytes: u64,
    estimated_allocation_bytes: Option<u64>,
}

/// Deadline for one standalone automatic pass that is not a phase of a larger
/// pass: the configured automatic budget, starting now.
pub fn automatic_retention_deadline(
    retention: &crate::defaults::RetentionConfig,
) -> Option<SystemTime> {
    SystemTime::now().checked_add(Duration::from_secs(
        retention.automatic_retention_max_run_seconds,
    ))
}

/// Run one bounded artifact-retention pass against an explicitly injected
/// data root when no other process owns it. `None` means another pass is
/// active; callers must remeasure before writing.
///
/// The cross-process exclusion this pass depends on is an `FsIndexLock` under
/// the data root, while the roots it reclaims from are supplied by the caller.
/// Resolving the lock's root ambiently meant two passes over the *same*
/// repository roots could take locks in two different installations and fail to
/// exclude each other.
///
/// `deadline` is the caller's share of its own pass budget. The pass never
/// grants itself a fresh budget: as a phase of `cleanup automatic-retention`
/// it is one slot in that pass's rotation, and taking a full budget of its own
/// is what left every later category with 0 ms on every pass.
pub fn try_run_automatic_artifact_retention_in_root(
    data_root: &Path,
    roots: Vec<PathBuf>,
    deadline: Option<SystemTime>,
    cursor: Option<ArtifactCleanupCursor>,
) -> Result<Option<ArtifactCleanupOutput>> {
    let retention = crate::defaults::load_config().retention;
    try_run_automatic_artifact_retention_with_config(
        data_root, &roots, &retention, deadline, cursor,
    )
}

fn try_run_automatic_artifact_retention_with_config(
    data: &Path,
    roots: &[PathBuf],
    retention: &crate::defaults::RetentionConfig,
    deadline: Option<SystemTime>,
    cursor: Option<ArtifactCleanupCursor>,
) -> Result<Option<ArtifactCleanupOutput>> {
    let Ok(_admission) = AUTOMATIC_ARTIFACT_RETENTION_ADMISSION
        .get_or_init(|| Mutex::new(()))
        .try_lock()
    else {
        return Ok(None);
    };
    let lock = FsIndexLockConfig {
        // Retention has its own deadline. An extra minute avoids stealing a
        // live owner at that boundary while recovering a crashed owner.
        stale_after: Duration::from_secs(
            retention
                .automatic_retention_max_run_seconds
                .saturating_add(60),
        ),
        ..AUTOMATIC_ARTIFACT_RETENTION_LOCK
    };
    let Some(_cross_process_owner) = FsIndexLock::try_acquire_in(data, lock)? else {
        return Ok(None);
    };
    run_automatic_artifact_retention_at(data, roots, retention, deadline, cursor).map(Some)
}

fn existing_unique_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter(|root| root.is_dir())
        .filter(|root| seen.insert(canonical_or_owned(root)))
        .collect()
}

fn below_reconstructable_reserve(root: &Path, reserve_bytes: u64) -> bool {
    disk_budget(
        &capacity_probe_root(root),
        "managed worktree",
        "worktree capacity is not measurable on this platform",
    )
    .available_bytes
    .is_some_and(|available| available < reserve_bytes)
}

fn reconstructable_admission_error(
    root: &Path,
    shortfall: ReserveShortfall,
    data_root: &Path,
) -> Error {
    let ReserveShortfall {
        available_bytes,
        reserve_bytes,
        estimated_allocation_bytes,
    } = shortfall;
    let required_bytes = reserve_bytes.saturating_add(estimated_allocation_bytes.unwrap_or(0));
    let holdings = data_root_reclaim::DataRootHoldings::measure(data_root);
    let path = root.display().to_string();
    let repository_root = git_root(root)
        .ok()
        .map(|repository_root| repository_root.display().to_string());
    let (inspect_action, apply_action) = if let Some(repository_root) = repository_root.clone() {
        (
            ExecutableAction::new(
                "capacity.reserve.inspect_repository_artifacts",
                "inspect reclaimable artifacts across repository worktrees",
                "homeboy",
                [
                    "cleanup",
                    "artifacts",
                    "--path",
                    repository_root.as_str(),
                    "--all-worktrees",
                    "--sort",
                    "size",
                    "--limit",
                    "100",
                ],
                ActionSafety::ReadOnly,
            ),
            ExecutableAction::new(
                "capacity.reserve.apply_repository_artifacts",
                "remove Homeboy-managed reclaimable artifacts across repository worktrees",
                "homeboy",
                [
                    "cleanup",
                    "artifacts",
                    "--path",
                    repository_root.as_str(),
                    "--all-worktrees",
                    "--merged-only",
                    "--sort",
                    "size",
                    "--limit",
                    "100",
                    "--apply",
                ],
                ActionSafety::Mutating,
            ),
        )
    } else {
        (
            ExecutableAction::new(
                "capacity.reserve.inspect_registered_repository_artifacts",
                "inspect reclaimable artifacts in registered repositories",
                "homeboy",
                ["cleanup", "--include", "repo-artifacts"],
                ActionSafety::ReadOnly,
            ),
            ExecutableAction::new(
                "capacity.reserve.apply_registered_repository_artifacts",
                "remove approved artifacts in registered repositories",
                "homeboy",
                ["cleanup", "--include", "repo-artifacts", "--apply"],
                ActionSafety::Mutating,
            ),
        )
    };
    let error = Error::capacity_reserve(CapacityReserveDetails {
        filesystem: path.clone(),
        available_bytes,
        reserve_bytes,
        shortfall_bytes: required_bytes.saturating_sub(available_bytes),
    })
    .with_action(inspect_action)
    .with_action(
        apply_action
        .requiring_confirmation("approve scoped rebuildable artifact removal"),
    )
    // Shared Cargo targets live outside every worktree, so the artifact
    // inventory above cannot see them (Extra-Chill/homeboy#15474).
    .with_action(ExecutableAction::new(
        "capacity.reserve.inspect_shared_cargo_targets",
        "inspect reclaimable shared Cargo target stores",
        "homeboy",
        ["cleanup", "--include", "shared-cargo-targets"],
        ActionSafety::ReadOnly,
    ))
    .with_hint("Inspect scoped rebuildable artifacts, then explicitly approve their removal if appropriate.")
    .with_hint(format!(
        "The enforced {reserve_bytes}-byte reserve is `retention.reconstructable_artifact_reserve_bytes` from {} (20 GiB when unset); inspect it with `homeboy config show retention` and change it with `homeboy config set /retention/reconstructable_artifact_reserve_bytes <bytes>`.",
        homeboy_paths::homeboy_json()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "Homeboy config".to_string()),
    ))
    .with_hint("Shared Cargo targets are not worktree artifacts; inspect them with `homeboy cleanup --include shared-cargo-targets`.");
    // Linked worktrees with no task-worktree record hold whole checkouts that
    // artifact cleanup never offers. Point at the inventory and the removal
    // path that reclaims merged ones safely (#16310).
    let error = match repository_root {
        Some(repository_root) => error.with_action(ExecutableAction::new(
            "capacity.reserve.inspect_repository_worktrees",
            "inventory linked worktrees, including ones with no task-worktree record",
            "git",
            ["-C", repository_root.as_str(), "worktree", "list"],
            ActionSafety::ReadOnly,
        )),
        None => error,
    };
    let mut error = if let Ok(repository_root) = git_root(root) {
        orphan_inventory_hints(error, &repository_root)
    } else {
        error
    };
    if let Some(estimate) = estimated_allocation_bytes {
        error = error.with_hint(format!(
            "This operation is estimated to allocate {estimate} bytes; admission requires available bytes minus that estimate to stay at or above the reserve."
        ));
    }
    error.details["estimated_allocation_bytes"] = json!(estimated_allocation_bytes);
    error.details["homeboy_data_root"] = json!(holdings);
    // Homeboy's own data root is often the largest reclaimable holder on the
    // volume; name it and the command that prunes it (#20404).
    let error = error
        .with_action(ExecutableAction::new(
            "capacity.reserve.inspect_homeboy_retained_storage",
            "explain storage Homeboy retains under its data root",
            "homeboy",
            ["cleanup", "retained-storage"],
            ActionSafety::ReadOnly,
        ))
        .with_action(
            ExecutableAction::new(
                "capacity.reserve.prune_homeboy_data_root",
                "remove Homeboy runtime temp, terminal runs and run artifacts past retention",
                "homeboy",
                data_root_reclaim::data_root_prune_args(),
                ActionSafety::Mutating,
            )
            .requiring_confirmation("approve Homeboy data-root retention"),
        )
        .with_hint(holdings.hint());
    error.with_hint(UNRECORDED_WORKTREE_RECLAIM_HINT)
}

fn orphan_inventory_hints(mut error: Error, root: &Path) -> Error {
    let deadline = Instant::now() + Duration::from_secs(2);
    let Ok(listing) = git::run_git_with_env_timeout(
        root,
        &["worktree", "list", "--porcelain"],
        "inventory orphan worktrees for capacity refusal",
        &[],
        Duration::from_secs(1),
    ) else {
        return error;
    };
    let Ok(records) = crate::worktree::list_unlocked() else {
        return error;
    };
    let recorded: HashSet<_> = records
        .worktrees
        .iter()
        .map(|record| canonical_or_owned(Path::new(&record.worktree_path)))
        .collect();
    for path in listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1)
    {
        if Instant::now() >= deadline {
            break;
        }
        let path = Path::new(path);
        if recorded.contains(&canonical_or_owned(path)) {
            continue;
        }
        let usage = path_usage::measure_path(
            path,
            path_usage::PathUsageOptions {
                deadline: Some(deadline),
                visit_budget: Some(10_000),
                ignore_errors: true,
                ..Default::default()
            },
        );
        if let Ok(usage) = usage {
            let qualifier = if usage.pending.is_empty() && usage.errors == 0 {
                ""
            } else {
                "at least "
            };
            error = error.with_hint(format!(
                "Orphan worktree {}: {qualifier}{} allocated bytes (including target/); inspect with `homeboy worktree status {}`.",
                path.display(), usage.usage.allocated_bytes, homeboy_engine_primitives::shell::shell_arg(&path.display().to_string())
            ));
        }
    }
    error
}

const UNRECORDED_WORKTREE_RECLAIM_HINT: &str = "Linked worktrees with no task-worktree record are orphans, not artifact candidates; inventory them with `git worktree list` and reclaim merged ones with `homeboy worktree remove <path>`, which removes an unrecorded worktree once it is clean, has nothing stashed, and its HEAD is contained upstream.";

#[cfg(test)]
fn run_automatic_artifact_retention_in(
    roots: &[PathBuf],
    retention: &crate::defaults::RetentionConfig,
    deadline: Option<SystemTime>,
) -> Result<ArtifactCleanupOutput> {
    run_automatic_artifact_retention_at(
        &crate::paths::homeboy_data()?,
        roots,
        retention,
        deadline,
        None,
    )
}

fn run_automatic_artifact_retention_at(
    data_root: &Path,
    roots: &[PathBuf],
    retention: &crate::defaults::RetentionConfig,
    deadline: Option<SystemTime>,
    cursor: Option<ArtifactCleanupCursor>,
) -> Result<ArtifactCleanupOutput> {
    // Resolve the shared cleanup policy before acquiring a cleanup run or
    // inspecting paths. Invalid persisted policy must never reach deletion.
    let policy = cleanup_policy_from_retention(retention, CleanupPolicyOverrides::default())?;
    let deadline = deadline.map(|deadline| {
        Instant::now()
            + deadline
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO)
    });
    let options = ArtifactCleanupOptions {
        apply: true,
        scope: ArtifactCleanupScope::RepositoryWorktrees,
        limit: Some(policy.scan_limit()),
        cursor,
        ..Default::default()
    };
    let automatic_policy = AutomaticArtifactRetentionPolicy {
        min_age_days: retention.reconstructable_artifact_days,
        reserve_bytes: retention.reconstructable_artifact_reserve_bytes,
    };
    crate::worktree::settle_terminal_task_worktrees_in_root(data_root, None)?;
    crate::worktree::retire_residue_in_root(data_root)?;
    let registry_quarantines =
        crate::worktree::reconcile_malformed_task_worktree_records_in_root(true, data_root)?;
    crate::worktree::with_task_worktree_registry_read_lock_in_root(data_root, || {
        let worktrees = discover_repo_artifact_worktrees(roots, data_root, true)?;
        let mut output = cleanup_artifacts_in_worktrees_with_active(
            data_root.to_path_buf(),
            worktrees,
            &options,
            false,
            registry_quarantines,
            ArtifactInventoryBounds {
                deadline,
                inspection_limit: Some(policy.scan_limit()),
                measurement_step_limit: None,
                automatic_policy: Some(automatic_policy),
            },
            ActiveWorktrees::resolve_in_root(data_root),
            Some(data_root),
        )?;
        output.next_command = (!output.scan_complete || output.remaining_count > 0)
            .then(|| "homeboy cleanup automatic-retention".to_string());
        Ok(output)
    })
}

/// A checkout Homeboy created: one its task-worktree registry records, or one
/// materialized under the Homeboy data root (Cook attempt scratch, baselines)
/// or a Lab runner's `_lab_workspaces`.
fn homeboy_owns_worktree(path: &Path, data_root: &Path, recorded: &HashSet<PathBuf>) -> bool {
    let path = canonical_or_owned(path);
    recorded.contains(&path)
        || path.starts_with(canonical_or_owned(data_root))
        || path.ancestors().any(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "_lab_workspaces")
        })
}

fn filesystem_available_bytes(path: &Path) -> Option<u64> {
    crate::observation::disk_budget::disk_budget(
        path,
        "artifact cleanup",
        "filesystem capacity is unavailable",
    )
    .available_bytes
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArtifactCleanupSort {
    #[default]
    Discovery,
    Size,
}

#[derive(Debug, Clone, Default)]
pub struct ResourceCleanupOptions {
    pub intent: ResourceCleanupIntent,
    pub artifacts: Option<ArtifactCleanupOptions>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ResourceCleanupOutput {
    pub command: &'static str,
    pub mode: &'static str,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub success_count: usize,
    pub failure_count: usize,
    pub skipped_count: usize,
    pub remaining_count: usize,
    pub reclaimed_bytes: u64,
    pub reclaimed_allocated_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<ArtifactCleanupOutput>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupOutput {
    pub command: &'static str,
    pub mode: &'static str,
    /// The resolved checkout selection, shared by dry-run and apply output.
    pub scope: ArtifactCleanupScope,
    pub root: String,
    pub worktree_count: usize,
    /// Number of artifact paths that reached bounded Git and usage inspection.
    pub inspected_count: usize,
    /// Number of worktrees entered, including those with no declared artifacts on disk.
    pub inspected_worktree_count: usize,
    /// False when the automatic inspection budget or runtime deadline stopped
    /// discovery. Counts and estimates then describe only the inspected prefix.
    pub scan_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<ArtifactCleanupCursor>,
    pub candidate_count: usize,
    pub skipped_count: usize,
    pub applied_count: usize,
    pub success_count: usize,
    pub failure_count: usize,
    pub remaining_count: usize,
    pub estimated_bytes: u64,
    /// Measured logical bytes for recursively inspected artifacts, or the
    /// observed filesystem availability delta for pressure-bypassed removals.
    pub reclaimed_bytes: u64,
    /// Disk actually charged to the artifacts, not the sum of apparent file
    /// sizes. Dependency trees are dominated by small files, so allocated bytes
    /// are what an operator watching free space actually gets back.
    pub estimated_allocated_bytes: u64,
    /// Inventory candidates are provisional until apply rechecks durable
    /// controller-runtime pins at the deletion boundary.
    pub candidate_eligibility: &'static str,
    /// Measured allocation for inspected artifacts, or the same observed
    /// filesystem availability delta for pressure-bypassed removals.
    pub reclaimed_allocated_bytes: u64,
    /// False when pressure candidates intentionally bypassed recursive usage
    /// measurement or discovery stopped before the full inventory was known.
    pub size_estimates_complete: bool,
    /// Sum of short, per-deletion increases in filesystem available bytes.
    /// The before/after evidence remains attached to each applied row.
    pub observed_filesystem_available_delta_bytes: u64,
    /// Replays the reviewed cleanup scope while eligible artifacts remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub summary: ArtifactCleanupSummary,
    pub worktrees: Vec<ArtifactCleanupWorktreeSummary>,
    pub candidates: Vec<ArtifactCleanupCandidate>,
    pub skipped: Vec<ArtifactCleanupSkipped>,
    pub applied: Vec<ArtifactCleanupApplied>,
    pub failed: Vec<ArtifactCleanupFailed>,
    pub registry_quarantines: Vec<crate::worktree::TaskWorktreeRegistryQuarantine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_run_ref: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupSummary {
    pub invocation_reclaimed_bytes: u64,
    pub remaining_candidate_count: usize,
    pub remaining_candidate_bytes: u64,
    pub previous_session_reclaimed_bytes: u64,
    pub cumulative_session_reclaimed_bytes: u64,
    pub session_state_path: Option<String>,
    pub session_state_error: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ArtifactCleanupSessionState {
    cumulative_reclaimed_bytes: u64,
}

/// Per-checkout roll-up. Aggregate cleanup spans many worktrees, and the unit an
/// operator acts on is the checkout: how much it is holding, and the command
/// that puts it back to work.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupWorktreeSummary {
    pub worktree: String,
    pub liveness: String,
    pub candidate_count: usize,
    pub skipped_count: usize,
    pub estimated_bytes: u64,
    pub estimated_allocated_bytes: u64,
    pub reclaimed_bytes: u64,
    pub reclaimed_allocated_bytes: u64,
    /// Commands that rehydrate what this invocation would remove or removed.
    pub rehydrate_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupCandidate {
    pub worktree: String,
    pub path: String,
    pub relative_path: String,
    pub kind: String,
    pub declared_by: String,
    /// Artifact class reported by the declaration owner.
    pub category: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    /// Whether byte and age fields came from recursive filesystem inspection.
    pub usage_measurement: String,
    /// Seconds since the newest write anywhere inside the artifact.
    pub age_seconds: Option<u64>,
    pub liveness: String,
    pub readiness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehydrate_command: Option<String>,
    pub source_dirty: bool,
    pub unpushed_commits: bool,
    pub pressure_eligible: bool,
    #[serde(skip)]
    pub(crate) age_gate_days: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupSkipped {
    pub worktree: String,
    pub path: String,
    pub relative_path: String,
    pub kind: String,
    pub declared_by: String,
    pub category: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupApplied {
    pub worktree: String,
    pub path: String,
    pub relative_path: String,
    pub kind: String,
    pub category: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub usage_measurement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem_accounting: Option<ArtifactCleanupFilesystemAccounting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehydrate_command: Option<String>,
    pub removed: bool,
    pub provenance: ArtifactCleanupDeletionProvenance,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupFilesystemAccounting {
    pub available_bytes_before: u64,
    pub available_bytes_after: u64,
    pub available_delta_bytes: u64,
}

/// Durable identity and decision facts for a reconstructable artifact removal.
/// `run_ref` resolves through `homeboy runs show <id>`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupDeletionProvenance {
    pub run_ref: String,
    pub deleted_at: String,
    pub policy: String,
    pub protection_decision: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArtifactCleanupFailed {
    pub worktree: String,
    pub path: String,
    pub relative_path: String,
    pub kind: String,
    pub category: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeInfo {
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactDeclaration {
    pub relative_path: String,
    pub kind: String,
    pub declared_by: String,
    /// Artifact class. Only reconstructable classes are removal candidates.
    pub category: String,
    pub reconstructable: bool,
    pub rehydrate_command: Option<String>,
    /// Age floor the declaration owner requires before removal.
    pub min_age_days: Option<u64>,
    /// Whether an active task worktree protects this declaration by default.
    pub liveness_protected: bool,
}

impl ArtifactDeclaration {
    fn readiness(&self) -> &'static str {
        if self.rehydrate_command.is_some() {
            READINESS_REHYDRATION_REQUIRED
        } else {
            READINESS_REBUILD_ON_DEMAND
        }
    }
}

#[derive(Debug, Default)]
struct GitSafety {
    source_dirty: bool,
    unpushed_commits: bool,
    dirty_paths: Vec<String>,
    /// Untracked, non-ignored entries. An artifact path holding these is not
    /// purely reconstructable output, so it is never removed.
    untracked_paths: Vec<String>,
}

/// Paths of checkouts Homeboy currently records as active task worktrees.
/// Resolved once per invocation so the registry is read a single time.
#[derive(Debug, Clone)]
struct ActiveWorktrees {
    paths: HashSet<PathBuf>,
    available: bool,
}

impl ActiveWorktrees {
    fn resolve() -> Self {
        Self::from_paths(crate::worktree::registry_active_paths_unlocked())
    }

    fn resolve_in_root(data_root: &Path) -> Self {
        Self::from_paths(crate::worktree::registry_active_paths_unlocked_in_root(
            data_root,
        ))
    }

    fn from_paths(paths: Result<Vec<String>>) -> Self {
        let Ok(paths) = paths else {
            return Self {
                paths: HashSet::new(),
                available: false,
            };
        };
        let paths = paths
            .into_iter()
            .map(|path| canonical_or_owned(Path::new(&path)))
            .collect();
        Self {
            paths,
            available: true,
        }
    }

    fn liveness(&self, worktree: &Path) -> &'static str {
        // A build holding the target lock wins over registry state. The registry
        // only knows about checkouts Homeboy manages, so an unmanaged clone --
        // or a managed one whose record is not `Active` -- read as idle and was
        // deleted mid-compile. One unscoped pass removed 12 targets totalling
        // 114 GiB, including a worktree that rebuilt to 5.7 GiB minutes later
        // (#9481).
        if cargo_build_lock_is_held(worktree) {
            return LIVENESS_ACTIVE_BUILD;
        }
        if !self.available {
            LIVENESS_UNKNOWN
        } else if self.paths.contains(&canonical_or_owned(worktree)) {
            LIVENESS_ACTIVE
        } else {
            LIVENESS_IDLE
        }
    }
}

/// Whether a Cargo build currently owns one of `worktree`'s target directories.
///
/// Cargo holds an exclusive advisory lock on `<target>/<profile>/.cargo-lock`
/// for the duration of a build and releases it on completion, so probing every
/// declared local Rust target answers "is something building here right now" for
/// ANY checkout — managed, unmanaged, or mid-rebase. Registry state cannot: it
/// only describes checkouts Homeboy created (#9481).
///
/// Deliberately fail-open. An unreadable or absent lock means "no evidence of a
/// build", never "definitely safe to delete" — the registry and age gates still
/// apply on top of this.
pub(crate) fn cargo_build_lock_is_held(worktree: &Path) -> bool {
    BUILTIN_ARTIFACT_PATHS
        .iter()
        .filter(|(_, kind)| *kind == "rust_target")
        .any(|(relative_path, _)| cargo_target_lock_is_held(&worktree.join(relative_path)))
}

/// Probe direct `<target>/<profile>` and cross-target
/// `<target>/<triple>/<profile>` Cargo layouts through no-follow descriptors.
#[cfg(unix)]
fn cargo_target_lock_is_held(target: &Path) -> bool {
    let Some(target) = open_directory(target) else {
        return false;
    };
    directory_has_held_cargo_lock(&target, 2)
}

/// Platforms without descriptor-relative no-follow traversal preserve the
/// established fail-open contract: no lock probe means no active-build evidence.
#[cfg(not(unix))]
fn cargo_target_lock_is_held(_target: &Path) -> bool {
    false
}

#[cfg(unix)]
fn directory_has_held_cargo_lock(target: &fs::File, remaining_depth: u8) -> bool {
    lock_in_directory_is_held(target)
        || (remaining_depth > 0
            && directory_has_child(target, |child| {
                directory_has_held_cargo_lock(&child, remaining_depth - 1)
            }))
}

#[cfg(unix)]
fn open_directory(path: &Path) -> Option<fs::File> {
    use std::ffi::CString;
    use std::os::unix::io::FromRawFd;

    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    (fd >= 0).then(|| unsafe { fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn directory_has_child(target: &fs::File, mut inspect: impl FnMut(fs::File) -> bool) -> bool {
    use std::ffi::CStr;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let duplicate = unsafe { libc::dup(target.as_raw_fd()) };
    if duplicate < 0 {
        return false;
    }
    let directory = unsafe { libc::fdopendir(duplicate) };
    if directory.is_null() {
        unsafe {
            libc::close(duplicate);
        }
        return false;
    }
    let mut held = false;
    loop {
        let entry = unsafe { libc::readdir(directory) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let fd = unsafe {
            libc::openat(
                target.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 && inspect(unsafe { fs::File::from_raw_fd(fd) }) {
            held = true;
            break;
        }
    }
    unsafe {
        libc::closedir(directory);
    }
    held
}

#[cfg(unix)]
fn lock_in_directory_is_held(target: &fs::File) -> bool {
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let lock = c".cargo-lock";
    let fd = unsafe {
        libc::openat(
            target.as_raw_fd(),
            lock.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let lock = unsafe { fs::File::from_raw_fd(fd) };
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(lock.as_raw_fd(), metadata.as_mut_ptr()) } != 0
        || unsafe { metadata.assume_init().st_mode & libc::S_IFMT } != libc::S_IFREG
    {
        return false;
    }
    path_lock_is_held(&lock)
}

/// Probe one advisory lock without blocking.
///
/// Acquiring it proves no build holds it; the lock is released immediately so
/// this never delays a build that starts during the probe.
#[cfg(unix)]
fn path_lock_is_held(lock: &fs::File) -> bool {
    use std::os::unix::io::AsRawFd;

    let fd = lock.as_raw_fd();
    let acquired = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if acquired == 0 {
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
        return false;
    }
    // EWOULDBLOCK is the only answer that means "someone else holds it".
    // Any other errno is an unusable probe, which must not read as active.
    io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
}

impl Default for ActiveWorktrees {
    fn default() -> Self {
        Self {
            paths: HashSet::new(),
            available: true,
        }
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn cleanup_artifacts(options: ArtifactCleanupOptions) -> Result<ArtifactCleanupOutput> {
    cleanup_artifact_checkouts(options, false)
}

/// Aggregate repo-artifacts inventory. The operator's sweep also includes
/// caller-owned Git worktrees, unlike unattended retention.
pub fn cleanup_repo_artifacts(options: ArtifactCleanupOptions) -> Result<ArtifactCleanupOutput> {
    cleanup_artifact_checkouts(options, true)
}

fn cleanup_artifact_checkouts(
    options: ArtifactCleanupOptions,
    repo_sweep: bool,
) -> Result<ArtifactCleanupOutput> {
    let registry_quarantines =
        crate::worktree::reconcile_malformed_task_worktree_records(options.apply)?;
    if options.apply {
        crate::worktree::settle_terminal_task_worktrees()?;
    }
    crate::worktree::with_task_worktree_registry_read_lock(|| {
        let root = resolve_root(&options)?;
        let worktrees = match options.scope {
            ArtifactCleanupScope::ExactCheckout => vec![WorktreeInfo { path: root.clone() }],
            ArtifactCleanupScope::RepositoryWorktrees if repo_sweep => {
                discover_repo_artifact_worktrees(
                    std::slice::from_ref(&root),
                    &crate::paths::homeboy_data()?,
                    false,
                )?
            }
            ArtifactCleanupScope::RepositoryWorktrees => discover_worktrees(&root)?,
        };
        let bounds = ArtifactInventoryBounds {
            deadline: options
                .max_scan_duration
                .and_then(|budget| Instant::now().checked_add(budget)),
            ..ArtifactInventoryBounds::default()
        };
        cleanup_artifacts_in_worktrees(
            root,
            worktrees,
            &options,
            true,
            registry_quarantines,
            bounds,
        )
    })
}

fn start_artifact_cleanup_run(
    root: &Path,
    data_root: Option<&Path>,
) -> Result<(crate::observation::ObservationStore, String)> {
    let store = match data_root {
        Some(data_root) => crate::observation::ObservationStore::open_initialized_at(
            crate::paths::observation_db_in_root(data_root),
        )?,
        None => crate::observation::ObservationStore::open_initialized()?,
    };
    let run = store.start_run(
        crate::observation::NewRunRecordBuilder::new("cleanup.artifacts")
            .command("homeboy cleanup artifacts")
            .cwd_path(root)
            .metadata(json!({ "cleanup": { "command": "cleanup.artifacts" } }))
            .build(),
    )?;
    Ok((store, run.id))
}

fn artifact_cleanup_run_status(failure_count: usize) -> crate::observation::RunStatus {
    if failure_count == 0 {
        crate::observation::RunStatus::Pass
    } else {
        crate::observation::RunStatus::Fail
    }
}

/// Remove declared rebuildable artifacts from one completed worktree without
/// inspecting sibling worktrees that may still be owned by active tasks.
pub fn cleanup_worktree_artifacts(worktree: &Path) -> Result<ArtifactCleanupOutput> {
    cleanup_worktree_artifacts_in_root(worktree, &crate::paths::homeboy_data()?)
}

/// Clean one completed worktree using the owning lifecycle's registry.
pub fn cleanup_worktree_artifacts_in_root(
    worktree: &Path,
    data_root: &Path,
) -> Result<ArtifactCleanupOutput> {
    let registry_quarantines =
        crate::worktree::reconcile_malformed_task_worktree_records_in_root(true, data_root)?;
    crate::worktree::settle_terminal_task_worktrees_in_root(data_root, None)?;
    crate::worktree::with_task_worktree_registry_read_lock_in_root(data_root, || {
        let root = git_root(worktree)?;
        let worktree = root.clone();
        cleanup_artifacts_in_worktrees_with_active(
            root,
            vec![WorktreeInfo { path: worktree }],
            &ArtifactCleanupOptions {
                apply: true,
                ..Default::default()
            },
            false,
            registry_quarantines,
            ArtifactInventoryBounds::default(),
            ActiveWorktrees::resolve_in_root(data_root),
            Some(data_root),
        )
    })
}

/// Candidates and skips discovered for a single worktree.
struct WorktreeCandidateScan {
    candidates: Vec<ArtifactCleanupCandidate>,
    skipped: Vec<ArtifactCleanupSkipped>,
    inspected_count: usize,
    scan_complete: bool,
    next_relative_path: Option<String>,
    measurement: Option<ArtifactMeasurementCursor>,
}

/// Scan one worktree for artifact-cleanup candidates. Fallible git/inventory
/// operations are contained here so the caller can skip a single bad worktree
/// (stale, non-Git, or vanished) without aborting the whole batch (#9925).
#[cfg(test)]
fn collect_worktree_candidates(
    worktree: &WorktreeInfo,
    options: &ArtifactCleanupOptions,
    active: &ActiveWorktrees,
    deadline: Option<Instant>,
    inspection_limit: Option<usize>,
    automatic_policy: Option<AutomaticArtifactRetentionPolicy>,
    next_relative_path: Option<&str>,
) -> Result<WorktreeCandidateScan> {
    collect_worktree_candidates_bounded(
        worktree,
        options,
        active,
        deadline,
        inspection_limit,
        None,
        automatic_policy,
        next_relative_path,
        None,
    )
}

fn collect_worktree_candidates_bounded(
    worktree: &WorktreeInfo,
    options: &ArtifactCleanupOptions,
    active: &ActiveWorktrees,
    deadline: Option<Instant>,
    inspection_limit: Option<usize>,
    measurement_step_limit: Option<usize>,
    automatic_policy: Option<AutomaticArtifactRetentionPolicy>,
    next_relative_path: Option<&str>,
    measurement: Option<&ArtifactMeasurementCursor>,
) -> Result<WorktreeCandidateScan> {
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    let mut inspected_count = 0;

    let declarations = artifact_declarations(&worktree.path)?;
    let start = next_relative_path.map_or(Ok(0), |next_relative_path| {
        declarations
            .iter()
            .position(|declaration| declaration.relative_path == next_relative_path)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "cursor",
                    "artifact cleanup cursor declaration is no longer present in the selected worktree",
                    None,
                    None,
                )
            })
    })?;
    let declarations = &declarations[start..];
    if options.merged_only && !branch_is_merged(&worktree.path) {
        for declaration in declarations {
            let artifact_path = worktree.path.join(&declaration.relative_path);
            if !artifact_path.exists() {
                continue;
            }
            skipped.push(skip_row(
                worktree,
                &declaration,
                artifact_path.to_string_lossy().to_string(),
                "worktree branch is not merged into its upstream",
            ));
        }
        return Ok(WorktreeCandidateScan {
            candidates,
            skipped,
            inspected_count,
            scan_complete: true,
            next_relative_path: None,
            measurement: None,
        });
    }
    // Resume the interrupted measurement before any other work in the pass
    // can spend its budget (#16293). The walk advances the persisted frontier
    // one entry at a time, so a pass that reaches it always makes progress;
    // the Git safety scan and the remaining eligibility gates only run once
    // this pass's slice of the measurement is either complete or yielded.
    let mut resumed_usage: Option<(String, PathUsage)> = None;
    if let Some(measurement) = measurement {
        let declaration = declarations.first().ok_or_else(|| {
            Error::internal_unexpected(
                "artifact cleanup measurement checkpoint has no declaration to resume",
            )
        })?;
        if next_relative_path != Some(declaration.relative_path.as_str()) {
            return Err(Error::internal_unexpected(
                "artifact cleanup measurement checkpoint does not match the resumed declaration",
            ));
        }
        let artifact_path = worktree.path.join(&declaration.relative_path);
        if artifact_path.exists() {
            match path_usage_resumable(
                &artifact_path,
                Some(measurement),
                deadline,
                measurement_step_limit,
            )? {
                PathUsageMeasurement::Complete(usage) => {
                    resumed_usage = Some((declaration.relative_path.clone(), usage));
                }
                PathUsageMeasurement::Interrupted(partial) => {
                    return Ok(WorktreeCandidateScan {
                        candidates,
                        skipped,
                        inspected_count,
                        scan_complete: false,
                        next_relative_path: Some(declaration.relative_path.clone()),
                        measurement: Some(partial),
                    });
                }
            }
        }
    }
    let safety = git_safety(&worktree.path)?;
    let liveness = active.liveness(&worktree.path);
    for declaration in declarations {
        let artifact_path = worktree.path.join(&declaration.relative_path);
        let display_path = artifact_path.to_string_lossy().to_string();
        if !artifact_path.exists() {
            continue;
        }
        if !is_safe_artifact_path(&declaration.relative_path) {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                "declared artifact path is not a safe repo-relative path",
            ));
            continue;
        }
        if !declaration.reconstructable {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                "declared artifact is a release asset retained for deployment",
            ));
            continue;
        }
        if has_tracked_changes_under(&safety.dirty_paths, &declaration.relative_path) {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                "artifact path contains tracked or staged source changes",
            ));
            continue;
        }
        if has_untracked_work_at(&safety.untracked_paths, &declaration.relative_path) {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                "artifact path holds untracked work that Git does not ignore",
            ));
            continue;
        }
        if inspection_limit.is_some_and(|limit| inspected_count >= limit) {
            return Ok(WorktreeCandidateScan {
                candidates,
                skipped,
                inspected_count,
                scan_complete: false,
                next_relative_path: Some(declaration.relative_path.clone()),
                measurement: None,
            });
        }
        inspected_count += 1;
        if tracks_files_under(&worktree.path, &declaration.relative_path)? {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                "artifact path contains files tracked by Git",
            ));
            continue;
        }
        let protected_by_activity = if declaration.kind == "rust_target" {
            liveness != LIVENESS_IDLE
        } else {
            declaration.liveness_protected
                && liveness != LIVENESS_IDLE
                && !options.include_active_worktrees
        };
        if protected_by_activity {
            skipped.push(skip_row(
                worktree,
                &declaration,
                display_path,
                if liveness == LIVENESS_UNKNOWN {
                    "task worktree registry could not be read; liveness-protected artifact retained"
                } else {
                    "checkout is a registered active task worktree"
                },
            ));
            continue;
        }

        let pressure_eligible = automatic_policy.is_some_and(|policy| {
            let accounting_path = artifact_path.parent().unwrap_or(&worktree.path);
            policy.reserve_bytes > 0
                && disk_budget(
                    accounting_path,
                    "reconstructable artifact",
                    "artifact capacity is not measurable on this platform",
                )
                .available_bytes
                .is_some_and(|available| available < policy.reserve_bytes)
        });

        // Under measured disk pressure, exact size and age are reporting details,
        // not safety gates. Walking a multi-gigabyte Cargo target before deleting
        // it can consume the entire retention budget, so leave those estimates
        // unknown and measure the filesystem delta after removal instead.
        let resumed = resumed_usage
            .as_ref()
            .filter(|(relative_path, _)| relative_path == &declaration.relative_path)
            .map(|(_, usage)| *usage);
        let usage = if pressure_eligible {
            PathUsage {
                logical_bytes: 0,
                allocated_bytes: 0,
                newest_modified: None,
            }
        } else if let Some(usage) = resumed {
            usage
        } else {
            match path_usage_resumable(&artifact_path, None, deadline, measurement_step_limit)? {
                PathUsageMeasurement::Complete(usage) => usage,
                PathUsageMeasurement::Interrupted(measurement) => {
                    return Ok(WorktreeCandidateScan {
                        candidates,
                        skipped,
                        inspected_count,
                        scan_complete: false,
                        next_relative_path: Some(declaration.relative_path.clone()),
                        measurement: Some(measurement),
                    });
                }
            }
        };
        let usage_measurement = if pressure_eligible {
            USAGE_NOT_MEASURED_PRESSURE
        } else {
            USAGE_MEASURED
        };
        let age_seconds = usage.age_seconds();
        let declaration_min_age_days = automatic_policy
            .map(|policy| {
                declaration
                    .min_age_days
                    .unwrap_or(0)
                    .max(policy.min_age_days)
            })
            .or(declaration.min_age_days);
        if let Some(min_age_days) =
            effective_min_age_days(options.min_age_days, declaration_min_age_days)
        {
            if !pressure_eligible && !meets_age_gate(age_seconds, min_age_days) {
                skipped.push(skip_row(
                    worktree,
                    &declaration,
                    display_path,
                    &format!("artifact was modified within the {min_age_days}-day age gate"),
                ));
                continue;
            }
        }

        candidates.push(ArtifactCleanupCandidate {
            worktree: worktree.path.to_string_lossy().to_string(),
            path: display_path.clone(),
            relative_path: declaration.relative_path.clone(),
            kind: declaration.kind.clone(),
            declared_by: declaration.declared_by.clone(),
            category: declaration.category.clone(),
            size_bytes: usage.logical_bytes,
            allocated_bytes: usage.allocated_bytes,
            usage_measurement: usage_measurement.to_string(),
            age_seconds,
            liveness: liveness.to_string(),
            readiness: declaration.readiness().to_string(),
            rehydrate_command: declaration.rehydrate_command.clone(),
            source_dirty: safety.source_dirty,
            unpushed_commits: safety.unpushed_commits,
            pressure_eligible,
            age_gate_days: effective_min_age_days(options.min_age_days, declaration_min_age_days),
        });
    }

    Ok(WorktreeCandidateScan {
        candidates,
        skipped,
        inspected_count,
        scan_complete: true,
        next_relative_path: None,
        measurement: None,
    })
}

/// The caller's age gate can only make a declaration stricter; neither source
/// may relax the other.
fn effective_min_age_days(
    caller_min_age_days: Option<u64>,
    declaration_min_age_days: Option<u64>,
) -> Option<u64> {
    match (caller_min_age_days, declaration_min_age_days) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// Apply the invocation's common eligibility rules after every candidate source
/// has contributed. Temp artifacts are discovered outside a Git worktree scan,
/// so filtering only during that scan left them outside the caller's age gate.
fn retain_commonly_eligible_candidates(
    candidates: &mut Vec<ArtifactCleanupCandidate>,
    skipped: &mut Vec<ArtifactCleanupSkipped>,
    options: &ArtifactCleanupOptions,
    active: &ActiveWorktrees,
) {
    candidates.retain(|candidate| {
        let liveness = active.liveness(Path::new(&candidate.worktree));
        if candidate.declared_by == "self_temp_root"
            && (candidate.liveness != LIVENESS_IDLE || liveness != LIVENESS_IDLE)
        {
            let reason = if liveness == LIVENESS_ACTIVE_BUILD
                || candidate.liveness == LIVENESS_ACTIVE_BUILD
            {
                format!(
                    "active_build: a Cargo build holds the target lock in {}",
                    candidate.worktree
                )
            } else {
                "checkout is active or its liveness could not be determined".to_string()
            };
            skipped.push(candidate_skip_row(candidate, reason));
            return false;
        }
        if let Some(min_age_days) = options.min_age_days {
            if candidate.pressure_eligible || meets_age_gate(candidate.age_seconds, min_age_days) {
                return true;
            }
            skipped.push(candidate_skip_row(
                candidate,
                format!("artifact was modified within the {min_age_days}-day age gate"),
            ));
            return false;
        }
        true
    });
}

/// An artifact whose age cannot be read fails the gate. An unreadable timestamp
/// is not evidence of staleness, and the gate exists to protect recent work.
fn meets_age_gate(age_seconds: Option<u64>, min_age_days: u64) -> bool {
    age_seconds.is_some_and(|age| age >= min_age_days.saturating_mul(SECONDS_PER_DAY))
}

/// A worktree-level skip row (no specific artifact declaration), used when an
/// entire worktree cannot be inspected.
fn worktree_skip_row(worktree: &WorktreeInfo, reason: String) -> ArtifactCleanupSkipped {
    ArtifactCleanupSkipped {
        worktree: worktree.path.to_string_lossy().to_string(),
        path: worktree.path.to_string_lossy().to_string(),
        relative_path: String::new(),
        kind: String::new(),
        declared_by: String::new(),
        category: String::new(),
        reason,
    }
}

fn cleanup_artifacts_in_worktrees(
    root: PathBuf,
    worktrees: Vec<WorktreeInfo>,
    options: &ArtifactCleanupOptions,
    include_self_temp_artifacts: bool,
    registry_quarantines: Vec<crate::worktree::TaskWorktreeRegistryQuarantine>,
    bounds: ArtifactInventoryBounds,
) -> Result<ArtifactCleanupOutput> {
    cleanup_artifacts_in_worktrees_with_active(
        root,
        worktrees,
        options,
        include_self_temp_artifacts,
        registry_quarantines,
        bounds,
        ActiveWorktrees::resolve(),
        None,
    )
}

fn cleanup_artifacts_in_worktrees_with_active(
    root: PathBuf,
    worktrees: Vec<WorktreeInfo>,
    options: &ArtifactCleanupOptions,
    include_self_temp_artifacts: bool,
    registry_quarantines: Vec<crate::worktree::TaskWorktreeRegistryQuarantine>,
    bounds: ArtifactInventoryBounds,
    mut active: ActiveWorktrees,
    data_root: Option<&Path>,
) -> Result<ArtifactCleanupOutput> {
    let ArtifactInventoryBounds {
        deadline,
        inspection_limit,
        measurement_step_limit,
        automatic_policy,
    } = bounds;
    // Baseline checkouts have their own liveness and reclamation policy. A
    // repo sweep must not strip build output from under a live Cook.
    let mut worktrees = worktrees;
    if options.scope == ArtifactCleanupScope::RepositoryWorktrees {
        use crate::worktree::cook_baselines::{is_cook_baseline, COOK_BASELINE_DIR};
        let artifact_root = match data_root {
            Some(root) => root.join("artifacts"),
            None => crate::artifacts::root()?,
        };
        if let Ok(root) = artifact_root.join(COOK_BASELINE_DIR).canonicalize() {
            worktrees
                .retain(|worktree| !is_cook_baseline(&root, &canonical_or_owned(&worktree.path)));
        }
    }
    let start = if let Some(cursor) = &options.cursor {
        if options.scope != ArtifactCleanupScope::RepositoryWorktrees
            || cursor.root != root.to_string_lossy()
            || cursor.merged_only != options.merged_only
            || cursor.min_age_days != options.min_age_days
            || cursor.include_active_worktrees != options.include_active_worktrees
        {
            return Err(Error::validation_invalid_argument(
                "cursor",
                "artifact cleanup cursor does not match the selected repository worktrees or filters",
                None,
                None,
            ));
        }
        // Worktrees are listed in path order, so a cursor whose worktree was
        // removed since the last pass (for example by `task_worktrees`)
        // resumes at the next path instead of refusing to advance.
        worktrees
            .iter()
            .position(|worktree| *worktree.path.to_string_lossy() >= *cursor.worktree)
            .unwrap_or(worktrees.len())
    } else {
        0
    };
    let resumes_cursor_worktree = |cursor: &&ArtifactCleanupCursor| {
        worktrees
            .get(start)
            .is_some_and(|worktree| cursor.worktree == worktree.path.to_string_lossy())
    };
    let automatic = automatic_policy.is_some();
    let cursor_for = |worktree: &WorktreeInfo, relative_path, measurement| {
        repository_artifact_cursor(
            &root,
            worktree,
            relative_path,
            measurement,
            options,
            automatic,
        )
    };
    let measurement_checkpoint = options
        .cursor
        .as_ref()
        .filter(resumes_cursor_worktree)
        .filter(|cursor| cursor.measurement_ref.is_some() || cursor.measurement_checksum.is_some())
        .map(|cursor| load_artifact_measurement_checkpoint(&root, cursor, automatic));
    let measurement_checkpoint = match measurement_checkpoint.transpose() {
        Err(_) if automatic => None, // A lost checkpoint can be remeasured.
        result => result?,
    };
    let resumed_relative_path = options
        .cursor
        .as_ref()
        .filter(resumes_cursor_worktree)
        .and_then(|cursor| cursor.next_relative_path.clone());
    let total_worktree_count = worktrees.len();
    let worktrees = &worktrees[start..];
    // Repository-wide pages bound declaration inspections, independent of sort.
    // The cursor records the next declaration, so no inspected candidate is
    // hidden by a post-scan candidate cap.
    let page_limit = (options.scope == ArtifactCleanupScope::RepositoryWorktrees)
        .then_some(options.limit)
        .flatten();
    let inspection_limit = match (inspection_limit, page_limit) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(limit), None) | (None, Some(limit)) => Some(limit),
        (None, None) => None,
    };
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    let mut inspected_count = 0;
    let mut inspected_worktree_count = 0;
    // An empty inventory (including a cursor past the last path) is complete.
    let mut scan_complete = true;
    let cleanup_run = options
        .apply
        .then(|| start_artifact_cleanup_run(&root, data_root))
        .transpose()?;
    let cleanup_run_ref = cleanup_run
        .as_ref()
        .map(|(_, run_id)| format!("homeboy://run/{run_id}"));
    // A repository-wide apply reclaims each worktree's candidates as soon as
    // that worktree is measured. A pass that reaches its deadline therefore
    // keeps every byte it already freed, and its cursor resumes after the
    // last processed path instead of discarding measured work (#19627).
    let streams_removal =
        options.apply && options.scope == ArtifactCleanupScope::RepositoryWorktrees;
    let mut streamed = Vec::new();
    let mut applied = Vec::new();
    let mut failed = Vec::new();
    let mut seen_artifacts = HashSet::new();
    // Durable pin references are resolved again at the apply boundary. The
    // full lifecycle-store read is deliberately excluded from inventory so a
    // bounded page cannot spend its entire deadline before its first cursor.
    if !registry_quarantines.is_empty() {
        active.available = false;
    }

    let mut next_cursor = None;
    for (index, worktree) in worktrees.iter().enumerate() {
        // The first worktree of a pass is scanned even when the budget is
        // already spent: its measurement walk honors the deadline per step
        // and still takes one persisted step, so the pass yields an advanced
        // frontier instead of an unchanged cursor (#16293). Later worktrees
        // are only entered with budget left; entering them on an expired
        // budget would emit a cursor that restarts their scan from scratch.
        let enters_on_expired_budget = index == 0;
        if !enters_on_expired_budget && deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            scan_complete = false;
            next_cursor = cursor_for(worktree, None, None)?;
            break;
        }
        let remaining_inspections =
            inspection_limit.map(|limit| limit.saturating_sub(inspected_count));
        if remaining_inspections == Some(0) {
            scan_complete = false;
            next_cursor = cursor_for(
                worktree,
                (index == 0)
                    .then(|| resumed_relative_path.clone())
                    .flatten(),
                (index == 0)
                    .then(|| {
                        measurement_checkpoint
                            .as_ref()
                            .map(|checkpoint| checkpoint.measurement.clone())
                    })
                    .flatten(),
            )?;
            break;
        }
        // A single stale/non-Git/vanished worktree candidate must not abort the
        // whole batch: classify it, record a bounded diagnostic, and continue so
        // independent valid worktrees are still cleaned (#9925).
        inspected_worktree_count += 1;
        match collect_worktree_candidates_bounded(
            worktree,
            options,
            &active,
            deadline,
            remaining_inspections,
            measurement_step_limit,
            automatic_policy,
            options
                .cursor
                .as_ref()
                .filter(|cursor| cursor.worktree == worktree.path.to_string_lossy())
                .and_then(|cursor| cursor.next_relative_path.as_deref()),
            options
                .cursor
                .as_ref()
                .filter(|cursor| cursor.worktree == worktree.path.to_string_lossy())
                .and_then(|_| {
                    measurement_checkpoint
                        .as_ref()
                        .map(|checkpoint| &checkpoint.measurement)
                }),
        ) {
            Ok(WorktreeCandidateScan {
                candidates: worktree_candidates,
                skipped: worktree_skipped,
                inspected_count: worktree_inspected_count,
                scan_complete: worktree_scan_complete,
                next_relative_path,
                measurement,
            }) => {
                inspected_count = inspected_count.saturating_add(worktree_inspected_count);
                if let (true, Some((_, run_id))) = (streams_removal, cleanup_run.as_ref()) {
                    let mut batch = worktree_candidates;
                    retain_commonly_eligible_candidates(&mut batch, &mut skipped, options, &active);
                    batch.retain(|candidate| {
                        seen_artifacts.insert(canonical_or_owned(Path::new(&candidate.path)))
                    });
                    let (now_applied, now_failed, now_skipped) =
                        apply_artifact_candidates(&batch, |candidate| {
                            apply_artifact_candidate(candidate, &active, run_id)
                        });
                    applied.extend(now_applied);
                    failed.extend(now_failed);
                    skipped.extend(now_skipped);
                    streamed.extend(batch);
                } else {
                    candidates.extend(worktree_candidates);
                }
                skipped.extend(worktree_skipped);
                if !worktree_scan_complete {
                    scan_complete = false;
                    next_cursor = cursor_for(worktree, next_relative_path, measurement)?;
                    break;
                }
                if inspection_limit.is_some_and(|limit| inspected_count >= limit)
                    && index + 1 < worktrees.len()
                {
                    scan_complete = false;
                    next_cursor = cursor_for(&worktrees[index + 1], None, None)?;
                    break;
                }
            }
            Err(error) => {
                skipped.push(worktree_skip_row(
                    worktree,
                    format!("worktree could not be inspected and was skipped: {error}"),
                ));
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    scan_complete = index + 1 == worktrees.len();
                    next_cursor = worktrees
                        .get(index + 1)
                        .map(|next| cursor_for(next, None, None))
                        .transpose()?
                        .flatten();
                    break;
                }
            }
        }
    }

    if include_self_temp_artifacts {
        for candidate in self_temp_artifact_candidates(options)? {
            inspected_count = inspected_count.saturating_add(1);
            candidates.push(candidate);
        }
    }
    retain_commonly_eligible_candidates(&mut candidates, &mut skipped, options, &active);

    // Several workspace roots can resolve to the same linked worktree. Count
    // each canonical artifact once before the global largest-first cap.
    candidates
        .retain(|candidate| seen_artifacts.insert(canonical_or_owned(Path::new(&candidate.path))));

    let bounded_candidates = order_and_limit_candidates(
        &mut candidates,
        options.sort,
        (options.scope == ArtifactCleanupScope::ExactCheckout)
            .then_some(options.limit)
            .flatten(),
    );

    let (now_applied, now_failed, apply_skipped) = if options.apply {
        let run_ref = cleanup_run
            .as_ref()
            .expect("apply cleanup has a provenance run")
            .1
            .clone();
        apply_artifact_candidates(&candidates, |candidate| {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(
                    "automatic cleanup runtime limit reached before removal".to_string(),
                );
            }
            apply_artifact_candidate(candidate, &active, &run_ref)
        })
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    applied.extend(now_applied);
    failed.extend(now_failed);
    skipped.extend(apply_skipped);
    if !streamed.is_empty() {
        candidates.extend(streamed);
        order_and_limit_candidates(&mut candidates, options.sort, None);
    }

    let estimated_bytes = candidates.iter().map(|row| row.size_bytes).sum();
    let reclaimed_bytes = applied.iter().map(applied_reclaimed_bytes).sum();
    let estimated_allocated_bytes = candidates.iter().map(|row| row.allocated_bytes).sum();
    let reclaimed_allocated_bytes = applied.iter().map(applied_reclaimed_allocated_bytes).sum();
    let observed_filesystem_available_delta_bytes = applied
        .iter()
        .filter_map(|row| row.filesystem_accounting.as_ref())
        .map(|accounting| accounting.available_delta_bytes)
        .sum();
    let size_estimates_complete = scan_complete
        && candidates
            .iter()
            .all(|candidate| candidate.usage_measurement == USAGE_MEASURED);
    let worktree_rows = worktree_summaries(&candidates, &skipped, &applied, &active);
    let success_count = applied.len();
    let failure_count = failed.len();
    let (remaining_count, remaining_candidate_bytes) =
        remaining_candidate_totals(&candidates, options.apply, deadline);
    let (bounded_remaining_count, bounded_remaining_bytes) =
        remaining_candidate_totals(&bounded_candidates, false, None);
    let remaining_count = remaining_count + bounded_remaining_count;
    let remaining_candidate_bytes = remaining_candidate_bytes + bounded_remaining_bytes;
    let summary = cleanup_summary(
        &root,
        automatic,
        options.apply,
        reclaimed_bytes,
        remaining_count,
        remaining_candidate_bytes,
    );

    let output = ArtifactCleanupOutput {
        command: "cleanup.artifacts",
        mode: if options.apply { "apply" } else { "dry_run" },
        scope: options.scope,
        root: root.to_string_lossy().to_string(),
        worktree_count: total_worktree_count,
        inspected_count,
        inspected_worktree_count,
        scan_complete,
        next_cursor: next_cursor.clone(),
        candidate_count: candidates.len(),
        skipped_count: skipped.len(),
        applied_count: success_count,
        success_count,
        failure_count,
        remaining_count,
        estimated_bytes,
        reclaimed_bytes,
        estimated_allocated_bytes,
        reclaimed_allocated_bytes,
        candidate_eligibility: "provisional_apply_recheck",
        size_estimates_complete,
        observed_filesystem_available_delta_bytes,
        next_command: (!scan_complete || (options.apply && remaining_count > 0))
            .then(|| artifact_cleanup_apply_command(options, next_cursor.as_ref())),
        summary,
        worktrees: worktree_rows,
        candidates,
        skipped,
        applied,
        failed,
        registry_quarantines,
        cleanup_run_ref,
    };
    if let Some((store, run_id)) = cleanup_run {
        if let Err(error) =
            store.record_run_phase(&run_id, "publish.cleanup", output.failure_count > 0)
        {
            crate::log_status!("observe", "phase timing persistence failed: {}", error);
        }
        store.finish_run(
            &run_id,
            artifact_cleanup_run_status(output.failure_count),
            Some(json!({
                "cleanup": {
                    "command": output.command,
                    "mode": output.mode,
                    "policy": "reconstructable artifact passed Git, age, and worktree activity gates",
                    "applied": output.applied,
                    "failed": output.failed,
                    "registry_quarantines": output.registry_quarantines,
                }
            })),
        )?;
    }
    if let Some(checkpoint) = measurement_checkpoint {
        let _ = fs::remove_file(checkpoint.path);
    }
    Ok(output)
}

fn artifact_cleanup_cursor(
    root: &Path,
    worktree: &WorktreeInfo,
    next_relative_path: Option<String>,
    measurement: Option<ArtifactMeasurementCursor>,
    options: &ArtifactCleanupOptions,
    automatic: bool,
) -> Result<ArtifactCleanupCursor> {
    let (measurement_ref, measurement_checksum) = match measurement {
        Some(measurement) => write_artifact_measurement_checkpoint(
            root,
            &worktree.path,
            next_relative_path.as_deref().ok_or_else(|| {
                Error::internal_unexpected(
                    "interrupted artifact measurement lacks its declaration path",
                )
            })?,
            measurement,
            automatic,
        )?,
        None => (None, None),
    };
    Ok(ArtifactCleanupCursor {
        root: root.to_string_lossy().to_string(),
        worktree: worktree.path.to_string_lossy().to_string(),
        next_relative_path,
        measurement_ref,
        measurement_checksum,
        merged_only: options.merged_only,
        min_age_days: options.min_age_days,
        include_active_worktrees: options.include_active_worktrees,
    })
}

fn artifact_measurement_checkpoint_path(
    root: &Path,
    reference: &str,
    automatic: bool,
) -> Result<PathBuf> {
    let reference = uuid::Uuid::parse_str(reference).map_err(|_| {
        Error::validation_invalid_argument(
            "cursor",
            "artifact cleanup measurement checkpoint reference is invalid",
            None,
            None,
        )
    })?;
    Ok(
        artifact_state_path(root, automatic)?.with_file_name(format!(
            "homeboy-cleanup-artifacts-measurement-{reference}.json"
        )),
    )
}

fn measurement_checkpoint_checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_artifact_measurement_checkpoint(
    root: &Path,
    worktree: &Path,
    relative_path: &str,
    measurement: ArtifactMeasurementCursor,
    automatic: bool,
) -> Result<(Option<String>, Option<String>)> {
    let reference = uuid::Uuid::new_v4().to_string();
    let checkpoint = ArtifactMeasurementCheckpoint {
        root: root.to_string_lossy().to_string(),
        worktree: worktree.to_string_lossy().to_string(),
        relative_path: relative_path.to_string(),
        measurement,
    };
    let bytes = serde_json::to_vec(&checkpoint).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize artifact cleanup measurement checkpoint".to_string()),
        )
    })?;
    let path = artifact_measurement_checkpoint_path(root, &reference, automatic)?;
    if path.exists() {
        return Err(Error::internal_unexpected(
            "artifact cleanup measurement checkpoint reference already exists",
        ));
    }
    crate::io::write_output_file_atomically(&path, &bytes, crate::io::OutputWriteOptions::file())
        .map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "write artifact cleanup measurement checkpoint {}",
                path.display()
            )),
        )
    })?;
    Ok((
        Some(reference),
        Some(measurement_checkpoint_checksum(&bytes)),
    ))
}

fn load_artifact_measurement_checkpoint(
    root: &Path,
    cursor: &ArtifactCleanupCursor,
    automatic: bool,
) -> Result<LoadedArtifactMeasurementCheckpoint> {
    let (reference, checksum) = match (&cursor.measurement_ref, &cursor.measurement_checksum) {
        (None, None) => {
            return Err(Error::validation_invalid_argument(
                "cursor",
                "artifact cleanup cursor is missing its measurement checkpoint",
                None,
                None,
            ))
        }
        (Some(reference), Some(checksum))
            if checksum.len() == 64 && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            (reference, checksum)
        }
        _ => {
            return Err(Error::validation_invalid_argument(
                "cursor",
                "artifact cleanup measurement checkpoint checksum is invalid",
                None,
                None,
            ))
        }
    };
    let path = artifact_measurement_checkpoint_path(root, reference, automatic)?;
    let bytes = fs::read(&path).map_err(|_| {
        Error::validation_invalid_argument(
            "cursor",
            "artifact cleanup measurement checkpoint is unavailable",
            None,
            None,
        )
    })?;
    if measurement_checkpoint_checksum(&bytes) != *checksum {
        return Err(Error::validation_invalid_argument(
            "cursor",
            "artifact cleanup measurement checkpoint checksum does not match",
            None,
            None,
        ));
    }
    let checkpoint: ArtifactMeasurementCheckpoint =
        serde_json::from_slice(&bytes).map_err(|_| {
            Error::validation_invalid_argument(
                "cursor",
                "artifact cleanup measurement checkpoint is invalid",
                None,
                None,
            )
        })?;
    if checkpoint.root != cursor.root
        || checkpoint.worktree != cursor.worktree
        || cursor.next_relative_path.as_deref() != Some(checkpoint.relative_path.as_str())
    {
        return Err(Error::validation_invalid_argument(
            "cursor",
            "artifact cleanup measurement checkpoint does not match the requested repository",
            None,
            None,
        ));
    }
    Ok(LoadedArtifactMeasurementCheckpoint {
        path,
        measurement: checkpoint.measurement,
    })
}

fn repository_artifact_cursor(
    root: &Path,
    worktree: &WorktreeInfo,
    next_relative_path: Option<String>,
    measurement: Option<ArtifactMeasurementCursor>,
    options: &ArtifactCleanupOptions,
    automatic: bool,
) -> Result<Option<ArtifactCleanupCursor>> {
    (options.scope == ArtifactCleanupScope::RepositoryWorktrees)
        .then(|| {
            artifact_cleanup_cursor(
                root,
                worktree,
                next_relative_path,
                measurement,
                options,
                automatic,
            )
        })
        .transpose()
}

/// Render an artifact cleanup invocation with its original scope and cursor.
pub fn artifact_cleanup_apply_command(
    options: &ArtifactCleanupOptions,
    cursor: Option<&ArtifactCleanupCursor>,
) -> String {
    use crate::error::posix_quote_arg;

    let mut command = "homeboy cleanup artifacts".to_string();
    if options.self_artifacts {
        command.push_str(" --self");
    } else if let Some(path) = &options.path {
        command.push_str(&format!(
            " --path {}",
            posix_quote_arg(&path.to_string_lossy())
        ));
    }
    if options.scope == ArtifactCleanupScope::RepositoryWorktrees {
        command.push_str(" --all-worktrees");
    }
    for temp_root in &options.temp_roots {
        command.push_str(&format!(
            " --temp-root {}",
            posix_quote_arg(&temp_root.to_string_lossy())
        ));
    }
    if options.sort == ArtifactCleanupSort::Size {
        command.push_str(" --sort size");
    }
    if let Some(limit) = options.limit {
        command.push_str(&format!(" --limit {limit}"));
    }
    if options.merged_only {
        command.push_str(" --merged-only");
    }
    if let Some(min_age_days) = options.min_age_days {
        command.push_str(&format!(" --min-age-days {min_age_days}"));
    }
    if options.include_active_worktrees {
        command.push_str(" --include-active-worktrees");
    }
    if let Some(cursor) = cursor {
        if let Ok(cursor) = serde_json::to_string(cursor) {
            command.push_str(&format!(" --cursor {}", posix_quote_arg(&cursor)));
        }
    }
    if options.apply {
        command.push_str(" --apply");
    }
    command
}

pub fn cleanup_resources(mut options: ResourceCleanupOptions) -> Result<ResourceCleanupOutput> {
    let apply = options.intent.is_apply();
    let mut artifacts = None;

    if let Some(mut artifact_options) = options.artifacts.take() {
        artifact_options.apply = apply;
        artifacts = Some(cleanup_artifacts(artifact_options)?);
    }

    let candidate_count = artifacts
        .as_ref()
        .map(|output| output.candidate_count)
        .unwrap_or(0);
    let applied_count = artifacts
        .as_ref()
        .map(|output| output.applied_count)
        .unwrap_or(0);
    let artifact_success_count = artifacts
        .as_ref()
        .map(|output| output.success_count)
        .unwrap_or(0);
    let artifact_failure_count = artifacts
        .as_ref()
        .map(|output| output.failure_count)
        .unwrap_or(0);
    let skipped_count = artifacts
        .as_ref()
        .map(|output| output.skipped_count)
        .unwrap_or(0);
    let remaining_count = artifacts
        .as_ref()
        .map(|output| output.remaining_count)
        .unwrap_or(0);
    let reclaimed_bytes = artifacts
        .as_ref()
        .map(|output| output.reclaimed_bytes)
        .unwrap_or(0);
    let reclaimed_allocated_bytes = artifacts
        .as_ref()
        .map(|output| output.reclaimed_allocated_bytes)
        .unwrap_or(0);
    Ok(ResourceCleanupOutput {
        command: "cleanup.resources",
        mode: options.intent.as_str(),
        candidate_count,
        applied_count,
        success_count: artifact_success_count,
        failure_count: artifact_failure_count,
        skipped_count,
        remaining_count,
        reclaimed_bytes,
        reclaimed_allocated_bytes,
        artifacts,
    })
}

fn order_and_limit_candidates(
    candidates: &mut Vec<ArtifactCleanupCandidate>,
    sort: ArtifactCleanupSort,
    limit: Option<usize>,
) -> Vec<ArtifactCleanupCandidate> {
    if sort == ArtifactCleanupSort::Size {
        candidates.sort_by(|left, right| {
            right
                .pressure_eligible
                .cmp(&left.pressure_eligible)
                .then_with(|| {
                    right
                        .size_bytes
                        .cmp(&left.size_bytes)
                        .then_with(|| left.path.cmp(&right.path))
                })
        });
    }

    limit
        .filter(|&limit| candidates.len() > limit)
        .map(|limit| candidates.split_off(limit))
        .unwrap_or_default()
}

fn cleanup_summary(
    root: &Path,
    automatic: bool,
    apply: bool,
    invocation_reclaimed_bytes: u64,
    remaining_candidate_count: usize,
    remaining_candidate_bytes: u64,
) -> ArtifactCleanupSummary {
    let mut session_state_path = None;
    let mut session_state_error = None;
    let mut previous_session_reclaimed_bytes = 0;
    let mut cumulative_session_reclaimed_bytes = invocation_reclaimed_bytes;

    match artifact_state_path(root, automatic) {
        Ok(path) => {
            session_state_path = Some(path.to_string_lossy().to_string());
            let mut state = read_cleanup_session_state(&path);
            previous_session_reclaimed_bytes = state.cumulative_reclaimed_bytes;
            if apply {
                state.cumulative_reclaimed_bytes = state
                    .cumulative_reclaimed_bytes
                    .saturating_add(invocation_reclaimed_bytes);
                cumulative_session_reclaimed_bytes = state.cumulative_reclaimed_bytes;
                if let Err(error) = write_cleanup_session_state(&path, &state) {
                    session_state_error = Some(error);
                }
            } else {
                cumulative_session_reclaimed_bytes = state.cumulative_reclaimed_bytes;
            }
        }
        Err(error) => {
            session_state_error = Some(error.to_string());
        }
    }

    ArtifactCleanupSummary {
        invocation_reclaimed_bytes,
        remaining_candidate_count,
        remaining_candidate_bytes,
        previous_session_reclaimed_bytes,
        cumulative_session_reclaimed_bytes,
        session_state_path,
        session_state_error,
    }
}

fn artifact_state_path(root: &Path, automatic: bool) -> Result<PathBuf> {
    if automatic {
        return Ok(root.join("automatic-repo-artifacts-session.json"));
    }
    cleanup_session_state_path(root)
}

fn cleanup_session_state_path(root: &Path) -> Result<PathBuf> {
    let git_common_dir = git::git_common_dir(root, None)?;
    Ok(git_common_dir.join("homeboy-cleanup-artifacts-session.json"))
}

fn read_cleanup_session_state(path: &Path) -> ArtifactCleanupSessionState {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_cleanup_session_state(
    path: &Path,
    state: &ArtifactCleanupSessionState,
) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let raw = serde_json::to_string_pretty(state).map_err(|error| error.to_string())?;
    fs::write(path, raw).map_err(|error| error.to_string())
}

fn remaining_candidate_totals(
    candidates: &[ArtifactCleanupCandidate],
    apply: bool,
    deadline: Option<Instant>,
) -> (usize, u64) {
    if !apply {
        return (
            candidates.len(),
            candidates.iter().map(|row| row.size_bytes).sum(),
        );
    }

    let mut count = 0;
    let mut bytes = 0;
    for candidate in candidates {
        let path = Path::new(&candidate.path);
        if path.exists() {
            count += 1;
            bytes += if candidate.pressure_eligible {
                candidate.size_bytes
            } else {
                path_usage_with_deadline(path, deadline)
                    .map(|usage| usage.logical_bytes)
                    .unwrap_or(candidate.size_bytes)
            };
        }
    }
    (count, bytes)
}

enum ArtifactCleanupCandidateApplyOutcome {
    Applied(Box<ArtifactCleanupApplied>),
    Failed(Error),
    Skipped(String),
}

fn apply_artifact_candidate(
    candidate: &ArtifactCleanupCandidate,
    active: &ActiveWorktrees,
    run_ref: &str,
) -> ArtifactCleanupCandidateApplyOutcome {
    apply_artifact_candidate_with_before_remove(candidate, active, run_ref, || {})
}

fn apply_artifact_candidate_with_before_remove(
    candidate: &ArtifactCleanupCandidate,
    active: &ActiveWorktrees,
    run_ref: &str,
    before_remove: impl FnOnce(),
) -> ArtifactCleanupCandidateApplyOutcome {
    // The enclosing registry read lease blocks Homeboy admission changes. This
    // early check avoids slow safety work for targets that are already active;
    // Cargo lock liveness is checked again at the deletion boundary below.
    if candidate.kind == "rust_target" {
        match active.liveness(Path::new(&candidate.worktree)) {
            LIVENESS_IDLE => {}
            // Name the build explicitly. "became a registered active task
            // worktree" is wrong for an unmanaged checkout and sends the
            // operator to the worktree registry to look for something that was
            // never there (#9481).
            LIVENESS_ACTIVE_BUILD => {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(format!(
                    "active_build: a Cargo build holds the target lock in {} — deleting it now would be regenerated immediately",
                    candidate.worktree
                ));
            }
            _ => {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(
                    "checkout became a registered active task worktree before removal".to_string(),
                );
            }
        }
    } else if candidate.liveness == LIVENESS_IDLE
        && active.liveness(Path::new(&candidate.worktree)) != LIVENESS_IDLE
    {
        return ArtifactCleanupCandidateApplyOutcome::Skipped(
            "checkout became active or its liveness became unknown before removal".to_string(),
        );
    }
    let path = Path::new(&candidate.path);
    if !path.exists() {
        return ArtifactCleanupCandidateApplyOutcome::Skipped(
            "artifact no longer exists after discovery".to_string(),
        );
    }
    let untracked_safety = match (candidate.declared_by.as_str(), candidate.kind.as_str()) {
        ("self_temp_root", "detached_homeboy_temp_artifact" | "partial_homeboy_temp_target") => {
            None
        }
        ("self_temp_root", "temp_homeboy_checkout_target") => Some(false),
        _ => Some(true),
    };
    if let Some(untracked_safety_required) = untracked_safety {
        let safety = match git_safety(Path::new(&candidate.worktree)) {
            Ok(safety) => safety,
            Err(error) => return ArtifactCleanupCandidateApplyOutcome::Failed(error),
        };
        if has_tracked_changes_under(&safety.dirty_paths, &candidate.relative_path) {
            return ArtifactCleanupCandidateApplyOutcome::Skipped(
                "artifact path gained tracked or staged source changes after discovery".to_string(),
            );
        }
        if untracked_safety_required
            && has_untracked_work_at(&safety.untracked_paths, &candidate.relative_path)
        {
            return ArtifactCleanupCandidateApplyOutcome::Skipped(
                "artifact path gained untracked work after discovery".to_string(),
            );
        }
        match tracks_files_under(Path::new(&candidate.worktree), &candidate.relative_path) {
            Ok(true) => {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(
                    "artifact path gained files tracked by Git after discovery".to_string(),
                );
            }
            Ok(false) => {}
            Err(error) => return ArtifactCleanupCandidateApplyOutcome::Failed(error),
        }
    }
    let available_before = candidate
        .pressure_eligible
        .then(|| filesystem_available_bytes(path.parent().unwrap_or(path)))
        .flatten();
    before_remove();
    // Git and controller probes above can take long enough for a checkout to
    // become active. Recheck every candidate that was idle at discovery: temp
    // Homeboy targets are not `rust_target` declarations but use Cargo's lock
    // protocol just the same.
    if candidate.kind == "rust_target" || candidate.liveness == LIVENESS_IDLE {
        match active.liveness(Path::new(&candidate.worktree)) {
            LIVENESS_IDLE => {}
            LIVENESS_ACTIVE_BUILD => {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(format!(
                    "active_build: a Cargo build holds the target lock in {} — deleting it now would be regenerated immediately",
                    candidate.worktree
                ));
            }
            _ => {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(
                    "checkout became active or its liveness became unknown before removal"
                        .to_string(),
                );
            }
        }
    }
    if !candidate.pressure_eligible {
        if let Some(min_age_days) = candidate.age_gate_days {
            let usage = match path_usage(path) {
                Ok(usage) => usage,
                Err(error) => return ArtifactCleanupCandidateApplyOutcome::Failed(error),
            };
            if !meets_age_gate(usage.age_seconds(), min_age_days) {
                return ArtifactCleanupCandidateApplyOutcome::Skipped(format!(
                    "artifact was modified within the {min_age_days}-day age gate after discovery"
                ));
            }
        }
    }
    match remove_artifact_path(path) {
        Ok(()) => ArtifactCleanupCandidateApplyOutcome::Applied(Box::new(applied_row(
            candidate,
            ArtifactCleanupDeletionProvenance {
                run_ref: format!("homeboy://run/{run_ref}"),
                deleted_at: chrono::Utc::now().to_rfc3339(),
                policy: "reconstructable artifact passed Git, age, and worktree activity gates"
                    .to_string(),
                protection_decision: "no registered active task worktree".to_string(),
            },
            available_before
                .zip(filesystem_available_bytes(path.parent().unwrap_or(path)))
                .map(|(available_bytes_before, available_bytes_after)| {
                    ArtifactCleanupFilesystemAccounting {
                        available_bytes_before,
                        available_bytes_after,
                        available_delta_bytes: available_bytes_after
                            .saturating_sub(available_bytes_before),
                    }
                }),
        ))),
        Err(error) => ArtifactCleanupCandidateApplyOutcome::Failed(error),
    }
}

fn apply_artifact_candidates<Remove>(
    candidates: &[ArtifactCleanupCandidate],
    mut remove: Remove,
) -> (
    Vec<ArtifactCleanupApplied>,
    Vec<ArtifactCleanupFailed>,
    Vec<ArtifactCleanupSkipped>,
)
where
    Remove: FnMut(&ArtifactCleanupCandidate) -> ArtifactCleanupCandidateApplyOutcome,
{
    let mut applied = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for candidate in candidates {
        match remove(candidate) {
            ArtifactCleanupCandidateApplyOutcome::Applied(row) => applied.push(*row),
            ArtifactCleanupCandidateApplyOutcome::Failed(error) => {
                failed.push(failed_row(candidate, error.message));
            }
            ArtifactCleanupCandidateApplyOutcome::Skipped(reason) => {
                skipped.push(candidate_skip_row(candidate, reason));
            }
        }
    }
    (applied, failed, skipped)
}

fn resolve_root(options: &ArtifactCleanupOptions) -> Result<PathBuf> {
    if options.path.is_some() && options.self_artifacts {
        return Err(Error::validation_invalid_argument(
            "self_artifacts",
            "cannot be combined with path",
            None,
            None,
        ));
    }

    let start = match options.path.as_deref() {
        Some(path) => path.to_path_buf(),
        None if options.self_artifacts => homeboy_source_checkout()?,
        None => std::env::current_dir().map_err(|e| {
            Error::internal_io(e.to_string(), Some("read current directory".to_string()))
        })?,
    };
    git_root(&start)
}

/// Start with persisted task worktrees, supplementing them with local Git
/// registrations for checkouts without a Homeboy record. No Git subprocess is
/// needed per configured root before the first artifact inspection.
fn discover_repo_artifact_worktrees(
    roots: &[PathBuf],
    data_root: &Path,
    owned_only: bool,
) -> Result<Vec<WorktreeInfo>> {
    let registered = crate::worktree::list_unlocked_in_root(data_root)?;
    let recorded: HashSet<_> = registered
        .worktrees
        .iter()
        .map(|record| canonical_or_owned(Path::new(&record.worktree_path)))
        .collect();
    let mut paths = HashSet::new();
    let mut common_dirs = HashSet::new();
    for root in roots
        .iter()
        .filter(|root| root.is_absolute() && root.is_dir())
    {
        let root = canonical_or_owned(root);
        if let Some((checkout, common)) = root
            .ancestors()
            .find_map(|path| checkout_common_dir(path).map(|common| (path, common)))
        {
            paths.insert(checkout.to_path_buf());
            common_dirs.insert(common);
        }
    }
    paths.extend(
        recorded
            .iter()
            .filter(|path| {
                path.is_absolute()
                    && checkout_common_dir(path).is_some_and(|common| common_dirs.contains(&common))
            })
            .cloned(),
    );
    for common in common_dirs {
        if common.file_name().is_some_and(|name| name == ".git") {
            if let Some(primary) = common
                .parent()
                .filter(|primary| checkout_common_dir(primary).as_ref() == Some(&common))
            {
                paths.insert(primary.to_path_buf());
            }
        }
        let Ok(entries) = fs::read_dir(common.join("worktrees")) else {
            continue;
        };
        for entry in entries.flatten() {
            let registration = entry.path();
            let Some(gitfile) = read_git_path(&registration, "gitdir", "") else {
                continue;
            };
            let Some(checkout) = gitfile.parent() else {
                continue;
            };
            if gitfile.file_name().is_some_and(|name| name == ".git")
                && read_git_path(checkout, ".git", "gitdir:").as_deref() == Some(&registration)
            {
                paths.insert(checkout.to_path_buf());
            }
        }
    }
    // Sharing a repository with a Cook does not confer ownership (#17871).
    let mut worktrees: Vec<_> = paths
        .into_iter()
        .filter(|path| !owned_only || homeboy_owns_worktree(path, data_root, &recorded))
        .map(|path| WorktreeInfo { path })
        .collect();
    sort_artifact_worktrees(&mut worktrees);
    Ok(worktrees)
}

fn checkout_common_dir(checkout: &Path) -> Option<PathBuf> {
    let dot_git = checkout.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git.canonicalize().ok()?
    } else {
        read_git_path(checkout, ".git", "gitdir:")?
    };
    if !git_dir.join("HEAD").is_file() {
        return None;
    }
    Some(read_git_path(&git_dir, "commondir", "").unwrap_or(git_dir))
}

fn read_git_path(directory: &Path, file: &str, prefix: &str) -> Option<PathBuf> {
    let raw = fs::read_to_string(directory.join(file)).ok()?;
    let path = raw.trim().strip_prefix(prefix)?.trim();
    if path.is_empty() {
        return None;
    }
    directory.join(path).canonicalize().ok()
}

fn discover_worktrees(root: &Path) -> Result<Vec<WorktreeInfo>> {
    let output = git::run_git(
        root,
        &["worktree", "list", "--porcelain"],
        "git worktree list",
    )?;
    let mut worktrees = Vec::new();
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktrees.push(WorktreeInfo {
                path: PathBuf::from(path),
            });
        }
    }
    if worktrees.is_empty() {
        worktrees.push(WorktreeInfo {
            path: root.to_path_buf(),
        });
    }
    sort_artifact_worktrees(&mut worktrees);
    Ok(worktrees)
}

fn sort_artifact_worktrees(worktrees: &mut [WorktreeInfo]) {
    // Path order is the cursor order.
    worktrees.sort_by(|left, right| {
        left.path
            .to_string_lossy()
            .cmp(&right.path.to_string_lossy())
    });
}

pub fn artifact_declarations(worktree: &Path) -> Result<Vec<ArtifactDeclaration>> {
    let mut declarations: Vec<ArtifactDeclaration> = BUILTIN_ARTIFACT_PATHS
        .iter()
        .map(|(relative_path, kind)| ArtifactDeclaration {
            relative_path: (*relative_path).to_string(),
            kind: (*kind).to_string(),
            declared_by: "homeboy:builtin_artifact_paths".to_string(),
            category: LEGACY_ARTIFACT_CATEGORY.to_string(),
            reconstructable: true,
            rehydrate_command: None,
            min_age_days: None,
            liveness_protected: true,
        })
        .collect();

    let config_path = worktree.join("homeboy.json");
    if config_path.exists() {
        let raw = fs::read_to_string(&config_path).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("read {}", config_path.display())),
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            Error::internal_json(
                e.to_string(),
                Some(format!("parse {}", config_path.display())),
            )
        })?;
        for path in value
            .get("artifact_cleanup_paths")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
        {
            declarations.push(ArtifactDeclaration {
                relative_path: path.to_string(),
                kind: "declared_artifact".to_string(),
                declared_by: "homeboy.json:artifact_cleanup_paths".to_string(),
                category: LEGACY_ARTIFACT_CATEGORY.to_string(),
                reconstructable: true,
                rehydrate_command: None,
                min_age_days: None,
                liveness_protected: false,
            });
        }
    }

    // Extension-owned declarations resolve last: a repository that names a path
    // explicitly has already decided how that path is treated, and the
    // ecosystem-wide rule must not override the repository-local one.
    declarations.extend(extension_artifact_declarations(worktree));

    let mut seen = HashSet::new();
    declarations.retain(|row| seen.insert(row.relative_path.clone()));
    Ok(declarations)
}

fn git_safety(worktree: &Path) -> Result<GitSafety> {
    let status = git::run_git(worktree, &["status", "--porcelain=v1"], "git status")?;
    let mut dirty_paths = Vec::new();
    let mut source_dirty = false;
    for line in status.lines() {
        if line.len() < 4 || line.starts_with("?? ") || line.starts_with("!! ") {
            continue;
        }
        let path = status_path(line);
        if !path.is_empty() {
            source_dirty = true;
            dirty_paths.push(path);
        }
    }

    let unpushed_commits = match git::run_git(
        worktree,
        &["rev-list", "--count", "@{upstream}..HEAD"],
        "git rev-list upstream",
    ) {
        Ok(count) => count.trim().parse::<u32>().unwrap_or(0) > 0,
        Err(_) => false,
    };

    Ok(GitSafety {
        source_dirty,
        unpushed_commits,
        dirty_paths,
        untracked_paths: untracked_paths(worktree)?,
    })
}

/// Untracked entries Git does not ignore, collapsed to whole directories so a
/// large untracked tree stays one row instead of a per-file listing.
///
/// Declared artifacts are normally ignored, so this list is empty in the common
/// case. When it is not, the path holds files nothing else is tracking — that is
/// work, not reconstructable output, and cleanup leaves it alone.
fn untracked_paths(worktree: &Path) -> Result<Vec<String>> {
    let output = git::run_git(
        worktree,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
        "git ls-files untracked",
    )?;
    Ok(output
        .lines()
        .map(|line| {
            line.trim()
                .trim_matches('"')
                .trim_end_matches('/')
                .to_string()
        })
        .filter(|line| !line.is_empty())
        .collect())
}

/// Returns true when the worktree's current branch is already merged into its
/// upstream tracking branch. "Merged" covers three git-native cases, so it is
/// agnostic to merge strategy and ecosystem:
///   1. HEAD has no commits ahead of `@{upstream}` (fast-forward / ancestor).
///   2. Every commit ahead of `@{upstream}` is reported as already-applied by
///      `git cherry` (prefix `-`), i.e. patch-equivalent — the rebase merge.
///   3. Same patch-equivalence covers squash-merges whose single commit lands
///      upstream with a matching patch-id.
///
/// When upstream cannot be resolved (no tracking branch) the worktree is
/// treated as NOT merged, so its artifacts are preserved conservatively.
fn branch_is_merged(worktree: &Path) -> bool {
    let ahead = match git::run_git(
        worktree,
        &["rev-list", "--count", "@{upstream}..HEAD"],
        "git rev-list upstream",
    ) {
        Ok(count) => count.trim().parse::<u32>().unwrap_or(u32::MAX),
        Err(_) => return false,
    };
    if ahead == 0 {
        return true;
    }

    // Commits exist ahead of upstream; treat as merged only if git reports
    // every one of them as already applied upstream (patch-equivalent).
    match git::run_git(
        worktree,
        &["cherry", "@{upstream}", "HEAD"],
        "git cherry upstream",
    ) {
        Ok(output) => {
            let mut saw_commit = false;
            for line in output.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                saw_commit = true;
                // `+ <sha>` means the commit is NOT present upstream.
                if line.starts_with('+') {
                    return false;
                }
            }
            saw_commit
        }
        Err(_) => false,
    }
}

fn status_path(line: &str) -> String {
    let raw = line.get(3..).unwrap_or_default();
    raw.rsplit(" -> ")
        .next()
        .unwrap_or(raw)
        .trim_matches('"')
        .to_string()
}

fn has_tracked_changes_under(dirty_paths: &[String], relative_path: &str) -> bool {
    let prefix = format!("{}/", relative_path.trim_end_matches('/'));
    dirty_paths
        .iter()
        .any(|path| path == relative_path || path.starts_with(&prefix))
}

/// Whether Git tracks anything inside the artifact path.
///
/// A committed artifact tree is content of record, not reconstructable output,
/// even when it is clean — a clean tree produces no status entry, so the
/// dirty-path guard alone would happily delete it. Declarations that match a
/// path some repository commits (generated output checked in on purpose) are
/// left alone instead of quietly rewriting that repository's working tree.
///
/// Scoped to one pathspec and evaluated only for paths that already passed the
/// cheaper gates, so this stays a small number of calls per checkout.
fn tracks_files_under(worktree: &Path, relative_path: &str) -> Result<bool> {
    git::run_git(
        worktree,
        &["ls-files", "--", relative_path],
        "git ls-files tracked",
    )
    .map(|listing| !listing.trim().is_empty())
}

/// Whether untracked, non-ignored work sits at, inside, or above the artifact
/// path.
///
/// The ancestor case matters as much as the descendant case: an artifact nested
/// inside an untracked directory is part of a tree Git is not accounting for,
/// and removing it would delete work nothing else records.
fn has_untracked_work_at(untracked_paths: &[String], relative_path: &str) -> bool {
    let artifact = relative_path.trim_end_matches('/');
    untracked_paths.iter().any(|path| {
        let path = path.trim_end_matches('/');
        path == artifact
            || path.starts_with(&format!("{artifact}/"))
            || artifact.starts_with(&format!("{path}/"))
    })
}

fn applied_row(
    candidate: &ArtifactCleanupCandidate,
    provenance: ArtifactCleanupDeletionProvenance,
    filesystem_accounting: Option<ArtifactCleanupFilesystemAccounting>,
) -> ArtifactCleanupApplied {
    ArtifactCleanupApplied {
        worktree: candidate.worktree.clone(),
        path: candidate.path.clone(),
        relative_path: candidate.relative_path.clone(),
        kind: candidate.kind.clone(),
        category: candidate.category.clone(),
        size_bytes: candidate.size_bytes,
        allocated_bytes: candidate.allocated_bytes,
        usage_measurement: candidate.usage_measurement.clone(),
        filesystem_accounting,
        rehydrate_command: candidate.rehydrate_command.clone(),
        removed: true,
        provenance,
    }
}

fn applied_reclaimed_bytes(applied: &ArtifactCleanupApplied) -> u64 {
    applied
        .filesystem_accounting
        .as_ref()
        .map(|accounting| accounting.available_delta_bytes)
        .unwrap_or(applied.size_bytes)
}

fn applied_reclaimed_allocated_bytes(applied: &ArtifactCleanupApplied) -> u64 {
    applied
        .filesystem_accounting
        .as_ref()
        .map(|accounting| accounting.available_delta_bytes)
        .unwrap_or(applied.allocated_bytes)
}

fn failed_row(candidate: &ArtifactCleanupCandidate, error: String) -> ArtifactCleanupFailed {
    ArtifactCleanupFailed {
        worktree: candidate.worktree.clone(),
        path: candidate.path.clone(),
        relative_path: candidate.relative_path.clone(),
        kind: candidate.kind.clone(),
        category: candidate.category.clone(),
        size_bytes: candidate.size_bytes,
        allocated_bytes: candidate.allocated_bytes,
        error,
    }
}

fn skip_row(
    worktree: &WorktreeInfo,
    declaration: &ArtifactDeclaration,
    path: String,
    reason: &str,
) -> ArtifactCleanupSkipped {
    ArtifactCleanupSkipped {
        worktree: worktree.path.to_string_lossy().to_string(),
        path,
        relative_path: declaration.relative_path.clone(),
        kind: declaration.kind.clone(),
        declared_by: declaration.declared_by.clone(),
        category: declaration.category.clone(),
        reason: reason.to_string(),
    }
}

fn candidate_skip_row(
    candidate: &ArtifactCleanupCandidate,
    reason: String,
) -> ArtifactCleanupSkipped {
    ArtifactCleanupSkipped {
        worktree: candidate.worktree.clone(),
        path: candidate.path.clone(),
        relative_path: candidate.relative_path.clone(),
        kind: candidate.kind.clone(),
        declared_by: candidate.declared_by.clone(),
        category: candidate.category.clone(),
        reason,
    }
}

/// Roll candidates, skips, and applied rows up per checkout.
///
/// Rehydration guidance is deduplicated per checkout: an operator needs the set
/// of commands that restores the checkout, not one line per removed path.
fn worktree_summaries(
    candidates: &[ArtifactCleanupCandidate],
    skipped: &[ArtifactCleanupSkipped],
    applied: &[ArtifactCleanupApplied],
    active: &ActiveWorktrees,
) -> Vec<ArtifactCleanupWorktreeSummary> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    for worktree in candidates
        .iter()
        .map(|row| &row.worktree)
        .chain(skipped.iter().map(|row| &row.worktree))
    {
        if seen.insert(worktree.clone()) {
            order.push(worktree.clone());
        }
    }

    order
        .into_iter()
        .map(|worktree| {
            let owned: Vec<_> = candidates
                .iter()
                .filter(|row| row.worktree == worktree)
                .collect();
            let removed: Vec<_> = applied
                .iter()
                .filter(|row| row.worktree == worktree)
                .collect();
            let mut rehydrate_commands = Vec::new();
            for command in owned.iter().filter_map(|row| row.rehydrate_command.clone()) {
                if !rehydrate_commands.contains(&command) {
                    rehydrate_commands.push(command);
                }
            }

            ArtifactCleanupWorktreeSummary {
                liveness: active.liveness(Path::new(&worktree)).to_string(),
                candidate_count: owned.len(),
                skipped_count: skipped
                    .iter()
                    .filter(|row| row.worktree == worktree)
                    .count(),
                estimated_bytes: owned.iter().map(|row| row.size_bytes).sum(),
                estimated_allocated_bytes: owned.iter().map(|row| row.allocated_bytes).sum(),
                reclaimed_bytes: removed.iter().copied().map(applied_reclaimed_bytes).sum(),
                reclaimed_allocated_bytes: removed
                    .iter()
                    .copied()
                    .map(applied_reclaimed_allocated_bytes)
                    .sum(),
                rehydrate_commands,
                worktree,
            }
        })
        .collect()
}

pub fn is_safe_artifact_path(relative_path: &str) -> bool {
    let path = Path::new(relative_path);
    !relative_path.is_empty()
        && relative_path != "."
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

pub mod path_usage;
use path_usage::PathUsage;

pub(crate) fn path_usage(path: &Path) -> Result<PathUsage> {
    path_usage_with_deadline(path, None)
}

enum PathUsageMeasurement {
    Complete(PathUsage),
    Interrupted(ArtifactMeasurementCursor),
}

fn path_usage_resumable(
    path: &Path,
    cursor: Option<&ArtifactMeasurementCursor>,
    deadline: Option<Instant>,
    step_limit: Option<usize>,
) -> Result<PathUsageMeasurement> {
    let mut cursor = cursor
        .cloned()
        .unwrap_or_else(|| ArtifactMeasurementCursor {
            pending_paths: vec![String::new()],
            logical_bytes: 0,
            allocated_bytes: 0,
            newest_modified_unix_seconds: None,
        });
    let mut pending = Vec::new();
    for relative in &cursor.pending_paths {
        if !relative.is_empty() && !is_safe_artifact_path(relative) {
            return Err(Error::validation_invalid_argument(
                "cursor",
                "artifact cleanup measurement cursor contains an unsafe path",
                None,
                None,
            ));
        }
        pending.push(path.join(relative));
    }
    let measured = path_usage::walk_paths(
        pending,
        path_usage::PathUsageOptions {
            deadline,
            visit_budget: step_limit,
            // Every continuation advances even if earlier work spent its deadline.
            allow_first_step: true,
            ..Default::default()
        },
        &mut Instant::now,
    )?;
    cursor.logical_bytes = cursor
        .logical_bytes
        .saturating_add(measured.usage.logical_bytes);
    cursor.allocated_bytes = cursor
        .allocated_bytes
        .saturating_add(measured.usage.allocated_bytes);
    let modified = measured
        .usage
        .newest_modified
        .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs());
    cursor.newest_modified_unix_seconds = cursor.newest_modified_unix_seconds.max(modified);
    cursor.pending_paths = measured
        .pending
        .into_iter()
        .map(|entry| {
            entry
                .strip_prefix(path)
                .ok()
                .and_then(|relative| relative.to_str())
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "cursor",
                        "artifact cleanup cannot resume a non-Unicode artifact path",
                        None,
                        None,
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?;
    if !cursor.pending_paths.is_empty() {
        return Ok(PathUsageMeasurement::Interrupted(cursor));
    }
    Ok(PathUsageMeasurement::Complete(PathUsage {
        logical_bytes: cursor.logical_bytes,
        allocated_bytes: cursor.allocated_bytes,
        newest_modified: cursor
            .newest_modified_unix_seconds
            .map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
    }))
}

fn path_usage_with_deadline(path: &Path, deadline: Option<Instant>) -> Result<PathUsage> {
    path_usage_with_deadline_and_now(path, deadline, &mut Instant::now)
}

fn path_usage_with_deadline_and_now(
    path: &Path,
    deadline: Option<Instant>,
    now: &mut impl FnMut() -> Instant,
) -> Result<PathUsage> {
    let measured = path_usage::walk_paths(
        vec![path.to_path_buf()],
        path_usage::PathUsageOptions {
            deadline,
            ..Default::default()
        },
        now,
    )?;
    if !measured.pending.is_empty() {
        return Err(Error::internal_unexpected(
            "artifact cleanup runtime limit reached during size inspection",
        ));
    }
    Ok(measured.usage)
}

fn remove_artifact_path(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| Error::internal_io(e.to_string(), Some(format!("stat {}", path.display()))))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        remove_artifact_directory(path)
    } else {
        fs::remove_file(path).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("remove file {}", path.display())),
            )
        })
    }
}

fn remove_artifact_directory(path: &Path) -> Result<()> {
    remove_artifact_directory_with(path, |path| fs::remove_dir_all(path), std::thread::sleep)
}

fn remove_artifact_directory_with<Remove, Sleep>(
    path: &Path,
    mut remove_dir_all: Remove,
    mut sleep: Sleep,
) -> Result<()>
where
    Remove: FnMut(&Path) -> io::Result<()>,
    Sleep: FnMut(Duration),
{
    for attempt in 1..=ARTIFACT_DIR_REMOVE_ATTEMPTS {
        match remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::DirectoryNotEmpty
                    && attempt < ARTIFACT_DIR_REMOVE_ATTEMPTS =>
            {
                sleep(ARTIFACT_DIR_REMOVE_RETRY_DELAY);
            }
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(format!("remove directory {}", path.display())),
                ));
            }
        }
    }

    Ok(())
}

fn git_root(path: &Path) -> Result<PathBuf> {
    let output = git::run_git(path, &["rev-parse", "--show-toplevel"], "git root").map_err(|_| {
        Error::validation_invalid_argument(
            "path",
            format!(
                "{} is not inside a git checkout; run `homeboy cleanup artifacts` from a checkout or pass `--path <PATH>`",
                path.display()
            ),
            Some(path.to_string_lossy().to_string()),
            None,
        )
        .with_hint(
            "Run from a git checkout or pass `--path <PATH>`, for example: `homeboy cleanup artifacts --path /path/to/checkout`.",
        )
    })?;
    Ok(PathBuf::from(output.trim()))
}

#[cfg(test)]
mod tests {
    /// #16149: a Lab-placed Cook's controller allocation is a plain checkout.
    /// The estimator sizes it from the repository's HEAD tree and never claims
    /// an estimate for a directory without one.
    mod checkout_allocation_tests {
        use super::super::estimated_checkout_allocation_bytes;

        #[test]
        fn sizes_a_committed_head_tree_and_declines_a_non_repository() {
            let (_root, repository) =
                crate::test_support::shared_committed_git_repo_fixture("fixture");
            let estimate =
                estimated_checkout_allocation_bytes(&repository).expect("committed HEAD tree");
            // One small README rounds to one block plus the fixed metadata
            // allowance; the estimate must stay orders of magnitude below the
            // flat 20 GiB reconstructable-artifact reserve.
            assert!(estimate >= 4096, "estimate covers the tracked blob");
            assert!(
                estimate < 1024 * 1024 * 1024,
                "a megabytes-scale source tree must not be sized like the flat reserve: {estimate}"
            );

            let plain = tempfile::tempdir().expect("non-repository dir");
            assert_eq!(estimated_checkout_allocation_bytes(plain.path()), None);
        }
    }

    /// #9481: a build holding the Cargo target lock must protect the target,
    /// whether or not Homeboy manages the checkout.
    ///
    /// The registry only knows checkouts Homeboy created, so an unmanaged clone
    /// read as `idle` and was deleted mid-compile. One unscoped pass removed 12
    /// targets totalling 114 GiB; one of them rebuilt to 5.7 GiB minutes later.
    #[cfg(unix)]
    mod active_build_lock_tests {
        use super::super::*;
        use std::os::unix::io::AsRawFd;

        fn target_with_lock(root: &std::path::Path, profile: &str) -> std::path::PathBuf {
            let dir = root.join("target").join(profile);
            std::fs::create_dir_all(&dir).expect("target profile dir");
            let lock = dir.join(".cargo-lock");
            std::fs::write(&lock, b"").expect("cargo lock");
            lock
        }

        /// Hold the lock the way Cargo does, for the life of the returned file.
        pub(super) fn hold(lock: &std::path::Path) -> std::fs::File {
            let file = std::fs::File::open(lock).expect("open lock");
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(rc, 0, "test must be able to take the lock");
            file
        }

        #[test]
        fn a_held_lock_in_any_target_layout_is_an_active_build() {
            for profile in [
                "target/debug",
                "target/release",
                ".cargo-target/debug",
                "target/aarch64-apple-darwin/release",
            ] {
                let dir = tempfile::tempdir().expect("worktree");
                let profile_dir = dir.path().join(profile);
                std::fs::create_dir_all(&profile_dir).expect("profile dir");
                let lock = profile_dir.join(".cargo-lock");
                std::fs::write(&lock, b"").expect("Cargo lock");
                let _held = hold(&lock);

                assert!(cargo_build_lock_is_held(dir.path()), "{profile}");
            }
        }

        #[test]
        fn a_symlinked_target_directory_is_not_traversed() {
            for link in [".cargo-target", "target/aarch64-apple-darwin"] {
                let dir = tempfile::tempdir().expect("worktree");
                let external = tempfile::tempdir().expect("external target");
                let profile = external.path().join("debug");
                std::fs::create_dir_all(&profile).expect("external profile dir");
                let lock = profile.join(".cargo-lock");
                std::fs::write(&lock, b"").expect("Cargo lock");
                let _held = hold(&lock);
                let link = dir.path().join(link);
                std::fs::create_dir_all(link.parent().unwrap()).expect("link parent");
                std::os::unix::fs::symlink(external.path(), &link).expect("link external target");

                assert!(!cargo_build_lock_is_held(dir.path()), "{}", link.display());
            }
        }

        /// Releasing must clear the signal, or a finished build would pin the
        /// target as undeletable forever.
        #[test]
        fn releasing_the_lock_clears_the_active_build_signal() {
            let dir = tempfile::tempdir().expect("worktree");
            let lock = target_with_lock(dir.path(), "debug");

            let held = hold(&lock);
            assert!(cargo_build_lock_is_held(dir.path()));
            drop(held);

            assert!(
                !cargo_build_lock_is_held(dir.path()),
                "a completed build must not keep the target protected"
            );
        }

        /// Fail open: no target, no lock file, and unreadable paths are all
        /// "no evidence of a build", never a probe failure that blocks cleanup.
        #[test]
        fn a_checkout_without_a_target_is_not_reported_as_building() {
            let dir = tempfile::tempdir().expect("worktree");
            assert!(!cargo_build_lock_is_held(dir.path()));

            std::fs::create_dir_all(dir.path().join("target/debug")).expect("empty profile");
            assert!(
                !cargo_build_lock_is_held(dir.path()),
                "a target directory with no lock file is not an active build"
            );

            target_with_lock(dir.path(), "debug");
            assert!(
                !cargo_build_lock_is_held(dir.path()),
                "an unheld lock file is not an active build"
            );
        }

        /// The protection must not depend on the worktree registry, which is
        /// the entire gap this closes.
        #[test]
        fn an_unmanaged_checkout_is_protected_while_building() {
            let dir = tempfile::tempdir().expect("worktree");
            let lock = target_with_lock(dir.path(), "debug");
            let _held = hold(&lock);

            // An empty registry: nothing here is a managed task worktree.
            let active = ActiveWorktrees::default();

            assert_eq!(
                active.liveness(dir.path()),
                LIVENESS_ACTIVE_BUILD,
                "an unmanaged checkout with a live build must not read as idle"
            );
        }

        #[test]
        fn an_idle_unmanaged_checkout_still_reads_as_idle() {
            let dir = tempfile::tempdir().expect("worktree");
            target_with_lock(dir.path(), "debug");
            let active = ActiveWorktrees::default();

            assert_eq!(active.liveness(dir.path()), LIVENESS_IDLE);
        }
    }

    use super::*;
    use tempfile::TempDir;

    #[cfg(not(unix))]
    #[test]
    fn an_existing_cargo_target_is_idle_without_supported_lock_probing() {
        let dir = TempDir::new().expect("worktree");
        std::fs::create_dir_all(dir.path().join(".cargo-target/debug"))
            .expect("Cargo target profile dir");

        assert!(!cargo_build_lock_is_held(dir.path()));
        assert_eq!(
            ActiveWorktrees::default().liveness(dir.path()),
            LIVENESS_IDLE
        );
    }

    #[test]
    fn safe_artifact_paths_are_repo_relative() {
        assert!(is_safe_artifact_path("target"));
        assert!(is_safe_artifact_path("runtime/generated-fixture"));
        assert!(!is_safe_artifact_path(""));
        assert!(!is_safe_artifact_path("."));
        assert!(!is_safe_artifact_path("./target"));
        assert!(!is_safe_artifact_path("../target"));
        assert!(!is_safe_artifact_path("/tmp/target"));
    }

    #[test]
    fn tracked_changes_under_artifact_path_are_detected() {
        let dirty = vec!["target/generated.rs".to_string(), "src/lib.rs".to_string()];
        assert!(has_tracked_changes_under(&dirty, "target"));
        assert!(!has_tracked_changes_under(&dirty, "node_modules"));
    }

    #[test]
    fn untracked_work_is_detected_at_inside_and_above_the_artifact_path() {
        let untracked = vec!["modules".to_string(), "build/notes.txt".to_string()];

        assert!(
            has_untracked_work_at(&untracked, "modules/alpha/deps"),
            "an artifact nested inside an untracked tree is protected"
        );
        assert!(
            has_untracked_work_at(&untracked, "modules"),
            "an artifact path that is itself untracked is protected"
        );
        assert!(
            has_untracked_work_at(&untracked, "build"),
            "untracked work inside the artifact path is protected"
        );
        assert!(!has_untracked_work_at(&untracked, "target"));
        assert!(
            !has_untracked_work_at(&untracked, "modules-generated"),
            "a shared name prefix is not a path prefix"
        );
    }

    #[test]
    fn declared_artifact_paths_are_loaded_from_homeboy_json() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("homeboy.json"),
            r#"{"artifact_cleanup_paths":["runtime/generated-fixture","target"]}"#,
        )
        .expect("write config");

        let declarations = artifact_declarations(tmp.path()).expect("declarations");

        assert!(declarations
            .iter()
            .any(|row| row.relative_path == "runtime/generated-fixture"));
        assert_eq!(
            declarations
                .iter()
                .filter(|row| row.relative_path == "target")
                .count(),
            1,
            "declared paths should not duplicate builtins"
        );
        let target = declarations
            .iter()
            .find(|row| row.relative_path == "target")
            .expect("target declaration");
        assert_eq!(target.kind, "rust_target");
        assert_eq!(target.declared_by, "homeboy:builtin_artifact_paths");
        assert!(target.liveness_protected);
        assert!(declarations
            .iter()
            .any(|row| row.relative_path == ".cargo-target" && row.kind == "rust_target"));
    }

    #[test]
    fn worktree_artifact_cleanup_removes_rebuildable_output_and_preserves_source() {
        // Applying cleanup records an observation run; keep it out of other tests' homes.
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        write_file(&repo.path().join("target/debug/app"), "artifact");
        write_file(
            &repo.path().join(".cargo-target/debug/app"),
            "Cargo artifact",
        );
        write_file(&repo.path().join("src/lib.rs"), "changed source");

        let output = cleanup_worktree_artifacts(repo.path()).expect("cleanup worktree artifacts");

        assert_eq!(output.worktree_count, 1);
        assert_eq!(output.applied_count, 2);
        assert!(!repo.path().join("target").exists());
        assert!(!repo.path().join(".cargo-target").exists());
        assert_eq!(
            fs::read_to_string(repo.path().join("src/lib.rs")).expect("source remains"),
            "changed source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn artifact_cleanup_keeps_cargo_target_with_active_cargo_lock() {
        let _home = crate::test_support::HomeGuard::new();
        use std::os::unix::io::AsRawFd;

        let repo = repo_with_ignored_artifacts();
        let lock_path = repo.path().join(".cargo-target/debug/.cargo-lock");
        write_file(&lock_path, "");
        let lock = fs::File::open(&lock_path).expect("open Cargo lock");
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "test must hold the Cargo lock"
        );

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            apply: true,
            ..Default::default()
        })
        .expect("cleanup active Cargo target");

        assert_eq!(output.applied_count, 0);
        assert!(repo.path().join(".cargo-target").exists());
        assert!(output
            .skipped
            .iter()
            .any(|row| row.relative_path == ".cargo-target" && row.reason.contains("active")));
    }

    #[cfg(unix)]
    #[test]
    fn artifact_cleanup_unlinks_cargo_target_symlink_without_following_it() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = repo_with_ignored_artifacts();
        let external = TempDir::new().expect("external artifact");
        write_file(&external.path().join("debug/app"), "external artifact");
        std::os::unix::fs::symlink(external.path(), repo.path().join(".cargo-target"))
            .expect("link external artifact");
        write_file(&repo.path().join(".git/info/exclude"), "/.cargo-target\n");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            apply: true,
            ..Default::default()
        })
        .expect("cleanup Cargo target symlink");

        assert_eq!(output.applied_count, 1);
        assert!(!repo.path().join(".cargo-target").exists());
        assert!(external.path().join("debug/app").exists());
    }

    #[test]
    fn automatic_artifact_retention_limits_inspection_across_roots() {
        crate::test_support::with_isolated_home(|_| {
            let small = git_repo();
            let large = git_repo();
            crate::worktree::record_removed_for_test("fixture-small", small.path());
            crate::worktree::record_removed_for_test("fixture-large", large.path());
            write_file(&small.path().join("target/debug/app"), "small");
            write_file(&large.path().join("target/debug/app"), &"L".repeat(128));
            let retention = crate::defaults::RetentionConfig {
                limit: 1,
                reconstructable_artifact_days: 0,
                ..Default::default()
            };
            let output = run_automatic_artifact_retention_in(
                &[small.path().to_path_buf(), large.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .expect("automatic retention");

            assert_eq!(output.applied_count, 1);
            assert_eq!(output.inspected_count, 1);
            assert!(!output.scan_complete);
            assert!(output.next_command.is_some());
            assert_ne!(
                small.path().join("target").exists(),
                large.path().join("target").exists(),
                "exactly one root fits on this page"
            );
        });
    }

    #[test]
    fn pressured_candidate_collection_skips_recursive_size_inspection() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions::default(),
                &ActiveWorktrees::default(),
                Some(Instant::now()),
                Some(1),
                Some(AutomaticArtifactRetentionPolicy {
                    min_age_days: 30,
                    reserve_bytes: u64::MAX,
                }),
                None,
            )
            .expect("pressure collection must not enter size traversal");

            assert_eq!(scan.candidates.len(), 1);
            assert!(scan.candidates[0].pressure_eligible);
            assert_eq!(scan.candidates[0].size_bytes, 0);
            assert_eq!(scan.candidates[0].allocated_bytes, 0);
            assert_eq!(scan.candidates[0].age_seconds, None);
            assert_eq!(
                scan.candidates[0].usage_measurement,
                USAGE_NOT_MEASURED_PRESSURE
            );
        });
    }

    #[test]
    fn automatic_retention_deletes_pressure_candidate_without_precomputed_size() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            crate::worktree::record_removed_for_test("fixture-idle", repo.path());
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let retention = crate::defaults::RetentionConfig {
                reconstructable_artifact_reserve_bytes: u64::MAX,
                ..Default::default()
            };
            let output = run_automatic_artifact_retention_in(
                &[repo.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .expect("pressure retention");

            assert_eq!(output.applied_count, 1);
            assert!(!repo.path().join("target").exists());
            assert!(output.candidates[0].pressure_eligible);
            assert_eq!(output.applied[0].size_bytes, 0);
            assert!(!output.size_estimates_complete);
            assert_eq!(
                output.applied[0].usage_measurement,
                USAGE_NOT_MEASURED_PRESSURE
            );
            let accounting = output.applied[0]
                .filesystem_accounting
                .as_ref()
                .expect("pressure deletion carries bounded filesystem evidence");
            assert_eq!(
                output.observed_filesystem_available_delta_bytes,
                accounting.available_delta_bytes
            );
            assert_eq!(output.reclaimed_bytes, accounting.available_delta_bytes);
            assert_eq!(
                output.reclaimed_allocated_bytes,
                accounting.available_delta_bytes
            );
        });
    }

    #[test]
    fn automatic_retention_reclaims_only_homeboy_created_worktrees() {
        crate::test_support::with_isolated_home(|_| {
            // A caller-owned checkout and a Homeboy task worktree of the same
            // repository, both holding idle dependencies under reserve pressure.
            let caller = git_repo();
            let task_parent = TempDir::new().expect("task parent");
            let task = task_parent.path().join("task-worktree");
            git(caller.path(), &["worktree", "add", task.to_str().unwrap()]);
            crate::worktree::record_removed_for_test("fixture-task", &task);
            for checkout in [caller.path(), task.as_path()] {
                write_file(&checkout.join("node_modules/pkg/index.js"), "dependency");
            }
            let retention = crate::defaults::RetentionConfig {
                reconstructable_artifact_days: 0,
                reconstructable_artifact_reserve_bytes: u64::MAX,
                ..Default::default()
            };

            let output = run_automatic_artifact_retention_in(
                &[caller.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .expect("automatic retention");

            assert!(caller.path().join("node_modules/pkg/index.js").exists());
            assert!(!task.join("node_modules").exists());
            assert_eq!(output.applied_count, 1);
            assert!(
                output.cleanup_run_ref.is_some(),
                "a deleting pass is traceable"
            );
        });
    }

    #[test]
    fn recursive_size_inspection_honors_the_cleanup_deadline() {
        let artifact = TempDir::new().expect("artifact");
        write_file(&artifact.path().join("nested/file"), "artifact");

        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        let mut observations = [started, deadline].into_iter();
        let error = path_usage_with_deadline_and_now(artifact.path(), Some(deadline), &mut || {
            observations.next().unwrap_or(deadline)
        })
        .expect_err("size traversal must stop when its shared deadline expires");

        assert!(error.message.contains("runtime limit"));
    }

    #[test]
    fn exhausted_automatic_deadline_checkpoints_the_first_owned_worktree() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            crate::worktree::record_removed_for_test("fixture-idle", repo.path());
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let retention = crate::defaults::RetentionConfig {
                automatic_retention_max_run_seconds: 0,
                reconstructable_artifact_days: 0,
                ..Default::default()
            };

            let output = run_automatic_artifact_retention_in(
                &[repo.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .expect("expired retention remains a bounded partial pass");

            assert!(!output.scan_complete);
            assert_eq!(output.inspected_count, 1);
            assert_eq!(output.inspected_worktree_count, 1);
            assert_eq!(output.applied_count, 0);
            assert!(output.next_cursor.unwrap().measurement_ref.is_some());
            assert!(repo.path().join("target/debug/app").exists());
        });
    }

    /// A scan budget must bound `cleanup_artifacts` itself.
    ///
    /// The `cleanup` aggregate gives each category a wall-clock wall. Without a
    /// budget of its own this scan ran unbounded until that wall killed the
    /// process, so a workspace too large to inventory inside the wall reported
    /// zero reclaimed bytes on every pass, forever (#12727).
    ///
    /// Both directions live in one test: an exhausted budget must not delete,
    /// and an ample budget must still reclaim — otherwise the bound could be
    /// satisfied by never doing any work. Kept as a single test because each
    /// applying `cleanup_artifacts` call contends on shared process state.
    #[test]
    fn a_scan_budget_bounds_the_pass_without_disabling_reclaim() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let artifact = repo.path().join("target/debug/app");
            write_file(&artifact, "artifact");

            let exhausted = cleanup_artifacts(ArtifactCleanupOptions {
                path: Some(repo.path().to_path_buf()),
                apply: true,
                // Already spent: the scan must stop at the first boundary.
                max_scan_duration: Some(Duration::ZERO),
                ..ArtifactCleanupOptions::default()
            })
            .expect("an exhausted budget is a bounded pass, not an error");

            assert_eq!(
                exhausted.applied_count, 0,
                "an exhausted budget must not delete"
            );
            assert!(
                artifact.exists(),
                "artifact must survive a budget that expired before inspection"
            );

            let ample = cleanup_artifacts(ArtifactCleanupOptions {
                path: Some(repo.path().to_path_buf()),
                apply: true,
                max_scan_duration: Some(Duration::from_secs(120)),
                ..ArtifactCleanupOptions::default()
            })
            .expect("ample budget");

            assert_eq!(ample.applied_count, 1, "an ample budget must reclaim");
            assert!(!artifact.exists(), "the reclaimed artifact must be gone");
        });
    }

    /// A pass that stops on its deadline keeps the bytes it already freed, and
    /// its cursor resumes after the last processed worktree (#19627). Before
    /// this, removal waited for the whole inventory, so an expired budget
    /// skipped every measured candidate and the next pass started over.
    #[test]
    fn deadline_bounded_apply_keeps_reclaimed_bytes_and_advances_its_cursor() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let linked = TempDir::new().expect("linked parent");
            let linked = linked.path().join("linked");
            git(
                repo.path(),
                &["worktree", "add", "-b", "linked", &linked.to_string_lossy()],
            );
            let mut worktrees = vec![
                WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                WorktreeInfo {
                    path: linked.clone(),
                },
            ];
            worktrees.sort_by(|left, right| {
                left.path
                    .to_string_lossy()
                    .cmp(&right.path.to_string_lossy())
            });
            for worktree in &worktrees {
                write_file(&worktree.path.join("target/debug/app"), "artifact");
            }
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                apply: true,
                ..ArtifactCleanupOptions::default()
            };

            let mut cursor: Option<ArtifactCleanupCursor> = None;
            let mut partial_pass_reclaimed = false;
            let mut finished = false;
            for _ in 0..64 {
                let page = cleanup_artifacts_in_worktrees(
                    repo.path().to_path_buf(),
                    worktrees.clone(),
                    &ArtifactCleanupOptions {
                        cursor: cursor.clone(),
                        ..options.clone()
                    },
                    false,
                    Vec::new(),
                    ArtifactInventoryBounds {
                        // Spent before the pass starts.
                        deadline: Some(Instant::now()),
                        ..ArtifactInventoryBounds::default()
                    },
                )
                .expect("a deadline-bounded pass is not an error");
                if page.scan_complete {
                    finished = true;
                    break;
                }
                if page.reclaimed_bytes > 0 {
                    partial_pass_reclaimed = true;
                    assert!(
                        !worktrees[0].path.join("target").exists(),
                        "bytes reclaimed by a partial pass stay reclaimed"
                    );
                }
                let next = page.next_cursor.expect("a partial pass resumes");
                assert_ne!(
                    Some(serde_json::to_value(&next).unwrap()),
                    cursor.as_ref().map(|c| serde_json::to_value(c).unwrap()),
                    "every pass advances its cursor"
                );
                cursor = Some(next);
            }

            assert!(partial_pass_reclaimed, "a timed-out pass reclaimed bytes");
            assert!(finished, "repeated passes finish the inventory");
            for worktree in &worktrees {
                assert!(!worktree.path.join("target").exists());
            }
        });
    }

    #[test]
    fn apply_rechecks_git_safety_after_candidate_discovery() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions::default(),
                &ActiveWorktrees::default(),
                None,
                None,
                None,
                None,
            )
            .expect("candidate discovery");
            let candidate = scan
                .candidates
                .into_iter()
                .find(|candidate| candidate.relative_path == "target")
                .expect("target candidate");
            write_file(&repo.path().join("target/operator-note.txt"), "keep me");
            git(repo.path(), &["add", "--force", "target/operator-note.txt"]);

            let outcome =
                apply_artifact_candidate(&candidate, &ActiveWorktrees::default(), "test-run");

            assert!(matches!(
                outcome,
                ArtifactCleanupCandidateApplyOutcome::Skipped(reason)
                    if reason.contains("gained tracked or staged source changes")
            ));
            assert!(repo.path().join("target/operator-note.txt").exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn apply_rechecks_cargo_lock_immediately_before_removal() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let lock = repo.path().join("target/debug/.cargo-lock");
            write_file(&repo.path().join("target/debug/app"), "artifact");
            write_file(&lock, "");
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions::default(),
                &ActiveWorktrees::default(),
                None,
                None,
                None,
                None,
            )
            .expect("candidate discovery");
            let candidate = scan
                .candidates
                .into_iter()
                .find(|candidate| candidate.relative_path == "target")
                .expect("target candidate");
            assert_eq!(
                ActiveWorktrees::default().liveness(repo.path()),
                LIVENESS_IDLE,
                "the build must begin after initial eligibility"
            );
            let mut held = None;

            let outcome = apply_artifact_candidate_with_before_remove(
                &candidate,
                &ActiveWorktrees::default(),
                "test-run",
                || held = Some(active_build_lock_tests::hold(&lock)),
            );

            assert!(matches!(
                outcome,
                ArtifactCleanupCandidateApplyOutcome::Skipped(reason)
                    if reason.starts_with("active_build:")
            ));
            assert!(repo.path().join("target/debug/app").exists());
            drop(held);
        });
    }

    #[cfg(unix)]
    #[test]
    fn apply_rechecks_active_build_for_an_opted_in_active_rust_target() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let lock = repo.path().join("target/debug/.cargo-lock");
            write_file(&repo.path().join("target/debug/app"), "artifact");
            write_file(&lock, "");
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions {
                    include_active_worktrees: true,
                    ..Default::default()
                },
                &ActiveWorktrees::default(),
                None,
                None,
                None,
                None,
            )
            .expect("candidate discovery");
            let mut candidate = scan
                .candidates
                .into_iter()
                .find(|candidate| candidate.relative_path == "target")
                .expect("target candidate");
            // The candidate was admitted with active-worktree cleanup opted in.
            // A build beginning afterward must still veto the final removal.
            candidate.liveness = LIVENESS_ACTIVE.to_string();
            let _held = active_build_lock_tests::hold(&lock);

            let outcome =
                apply_artifact_candidate(&candidate, &ActiveWorktrees::default(), "test-run");

            assert!(matches!(
                outcome,
                ArtifactCleanupCandidateApplyOutcome::Skipped(reason)
                    if reason.starts_with("active_build:")
            ));
            assert!(repo.path().join("target").exists());
        });
    }

    #[test]
    fn apply_fails_closed_when_git_can_no_longer_be_inspected() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions::default(),
                &ActiveWorktrees::default(),
                None,
                None,
                None,
                None,
            )
            .expect("candidate discovery");
            let candidate = scan
                .candidates
                .into_iter()
                .find(|candidate| candidate.relative_path == "target")
                .expect("target candidate");
            fs::rename(
                repo.path().join(".git"),
                repo.path().join(".git-unavailable"),
            )
            .expect("make Git metadata unavailable");

            let outcome =
                apply_artifact_candidate(&candidate, &ActiveWorktrees::default(), "test-run");

            assert!(matches!(
                outcome,
                ArtifactCleanupCandidateApplyOutcome::Failed(_)
            ));
            assert!(repo.path().join("target/debug/app").exists());
        });
    }

    #[test]
    fn automatic_artifact_retention_rejects_invalid_policy_without_mutation() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            write_file(&repo.path().join("target/debug/app"), "artifact");
            let retention = crate::defaults::RetentionConfig {
                limit: 0,
                reconstructable_artifact_days: 0,
                ..Default::default()
            };

            assert!(run_automatic_artifact_retention_in(
                &[repo.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .is_err());
            assert!(repo.path().join("target").exists());
        });
    }

    #[test]
    fn automatic_artifact_retention_keeps_active_cargo_targets() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("target/debug/app"), "artifact");
            register_active_task_worktree(repo.path());
            let retention = crate::defaults::RetentionConfig {
                reconstructable_artifact_days: 0,
                ..Default::default()
            };

            let output = run_automatic_artifact_retention_in(
                &[repo.path().to_path_buf()],
                &retention,
                automatic_retention_deadline(&retention),
            )
            .expect("automatic retention");

            assert_eq!(output.applied_count, 0);
            assert!(repo.path().join("target").exists());
            assert!(output
                .skipped
                .iter()
                .any(|row| row.reason.contains("active task worktree")));
        });
    }

    #[test]
    fn reserve_error_inventories_unrecorded_worktree_bytes() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            let worktree = repo.path().with_extension("orphan-worktree");
            git::run_git(
                repo.path(),
                &[
                    "worktree",
                    "add",
                    "-b",
                    "orphan",
                    &worktree.display().to_string(),
                ],
                "test worktree",
            )
            .unwrap();
            write_file(&worktree.join("target/debug/app"), "rebuildable output");
            let error = reconstructable_admission_error(
                repo.path(),
                ReserveShortfall {
                    available_bytes: 1,
                    reserve_bytes: 100,
                    estimated_allocation_bytes: None,
                },
                &homeboy_paths::homeboy_data().expect("data root"),
            );
            assert!(error
                .hints
                .iter()
                .any(|hint| hint.message.contains("Orphan worktree")
                    && hint.message.contains("allocated bytes (including target/)")));
            git::run_git(
                repo.path(),
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &worktree.display().to_string(),
                ],
                "test cleanup",
            )
            .unwrap();
        });
    }

    #[test]
    fn pressure_admission_preserves_active_artifacts_and_refuses_when_reserve_remains_unmet() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("target/debug/app"), "active artifact");
            register_active_task_worktree(repo.path());
            crate::defaults::save_config(&crate::defaults::HomeboyConfig {
                retention: crate::defaults::RetentionConfig {
                    reconstructable_artifact_reserve_bytes: u64::MAX,
                    ..Default::default()
                },
                ..Default::default()
            })
            .expect("save retention");

            let error = admit_reconstructable_artifact_work(vec![repo.path().to_path_buf()], None)
                .expect_err("a measured reserve breach must refuse new managed work");

            assert_eq!(error.code.as_str(), "resource.capacity_reserve");
            assert_eq!(error.details["reserve_bytes"], u64::MAX);
            assert_eq!(
                error.details["shortfall_bytes"],
                u64::MAX - error.details["available_bytes"].as_u64().unwrap()
            );
            assert_eq!(
                error.details["filesystem"],
                repo.path().display().to_string()
            );
            assert_eq!(error.details["_homeboy_actions"][0]["safety"], "read_only");
            assert_eq!(error.details["_homeboy_actions"][1]["safety"], "mutating");
            assert_eq!(
                error.details["_homeboy_actions"][1]["required_confirmations"][0],
                "approve scoped rebuildable artifact removal"
            );
            assert_eq!(
                error.details["_homeboy_actions"][0]["args"][4],
                "--all-worktrees"
            );
            assert_eq!(error.details["_homeboy_actions"][0]["args"][5], "--sort");
            assert_eq!(
                error.details["_homeboy_actions"][1]["args"][5],
                "--merged-only"
            );
            // Extra-Chill/homeboy#15474: shared Cargo targets are outside
            // every worktree, so recovery names their own inventory too.
            assert_eq!(
                error.details["_homeboy_actions"][2]["id"],
                "capacity.reserve.inspect_shared_cargo_targets"
            );
            assert_eq!(error.details["_homeboy_actions"][2]["safety"], "read_only");
            assert_eq!(
                error.details["_homeboy_actions"][2]["args"],
                json!(["cleanup", "--include", "shared-cargo-targets"])
            );
            // #16310: unrecorded worktrees are inventoried, not hidden.
            assert_eq!(
                error.details["_homeboy_actions"][3]["id"],
                "capacity.reserve.inspect_repository_worktrees"
            );
            assert_eq!(error.details["_homeboy_actions"][3]["safety"], "read_only");
            assert!(error
                .hints
                .iter()
                .any(|hint| hint.message.contains("homeboy worktree remove <path>")));
            assert!(repo.path().join("target/debug/app").exists());
        });
    }

    /// #20404: the configured reserve is the reserve (no hidden 10% floor),
    /// the check is sized to the operation, and a true shortfall first prunes
    /// Homeboy's own data root, even outside Git, then names what it holds.
    #[test]
    fn reconstructable_admission_enforces_configured_reserve_and_reports_homeboy_holdings() {
        crate::test_support::with_isolated_home(|_| {
            let build_root = tempfile::tempdir().expect("non-repository build root");
            let data_root = homeboy_paths::homeboy_data().expect("data root");
            write_file(&data_root.join("artifacts/held.bin"), &"x".repeat(1 << 20));
            let budget = disk_budget(build_root.path(), "test", "unmeasurable");
            let (available, total) = (budget.available_bytes.unwrap(), budget.total_bytes.unwrap());
            // Below free space and below 10% of the filesystem (and its cap).
            let small_reserve = (available.min(total / 10).min(1 << 30) / 2).max(1);
            for (reserve, estimate, admits) in [
                (small_reserve, Some(4096), true),
                (small_reserve, Some(u64::MAX), false),
            ] {
                crate::defaults::save_config(&crate::defaults::HomeboyConfig {
                    retention: crate::defaults::RetentionConfig {
                        reconstructable_artifact_reserve_bytes: reserve,
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .expect("save retention");
                let preview = reconstructable_artifact_capacity_preview(build_root.path());
                assert_eq!(preview["reserved_bytes"], reserve);
                let expired = crate::engine::temp::allocate_scratch("t", "t", Duration::ZERO)
                    .expect("expired scratch");

                let result = admit_reconstructable_artifact_work_in_root(
                    &data_root,
                    vec![build_root.path().to_path_buf()],
                    estimate,
                );

                assert_eq!(result.is_ok(), admits, "{result:?}");
                let Err(error) = result else { continue };
                assert_eq!(error.code.as_str(), "resource.capacity_reserve");
                assert_eq!(error.details["reserve_bytes"], reserve);
                assert!(!Path::new(&expired.path).exists(), "data root pruned first");
                let held = &error.details["homeboy_data_root"]["categories"];
                assert!(held
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["name"] == "artifacts"
                        && row["bytes"].as_u64().unwrap() >= 1 << 20));
                assert!(error.hints.iter().any(|hint| hint.message.contains(
                    "`homeboy --placement local cleanup --include runtime-tmp,terminal-runs,persisted-run-artifacts,orphaned-artifact-bytes --apply`"
                )));
            }
        });
    }

    #[test]
    fn pressured_artifact_admissions_share_one_retention_owner_in_process() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let _owner = AUTOMATIC_ARTIFACT_RETENTION_ADMISSION
                .get_or_init(|| Mutex::new(()))
                .lock()
                .expect("hold retention owner");

            let result = try_run_automatic_artifact_retention_with_config(
                &homeboy_paths::homeboy_data().expect("data root"),
                &[repo.path().to_path_buf()],
                &crate::defaults::RetentionConfig::default(),
                None,
                None,
            )
            .expect("busy admission is not an error");

            assert!(
                result.is_none(),
                "a concurrent admission must not start a second pass"
            );
        });
    }

    #[test]
    fn self_artifact_manifest_must_be_homeboy_crate() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"other\"\n",
        )
        .expect("write manifest");

        let err = validate_homeboy_manifest_dir(tmp.path()).expect_err("reject non-homeboy crate");

        assert_eq!(err.code, crate::ErrorCode::ValidationInvalidArgument);
    }

    #[test]
    fn self_artifact_manifest_rejects_packaged_cargo_registry_source() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"homeboy\"\n",
        )
        .expect("write manifest");

        let err = validate_homeboy_manifest_dir(tmp.path()).expect_err("reject packaged source");

        assert_eq!(err.code, crate::ErrorCode::ValidationInvalidArgument);
        assert!(err.message.contains("is not a Homeboy source git checkout"));
        assert!(err.hints.iter().any(|hint| {
            hint.message
                .contains("requires a source checkout, not a packaged Cargo registry source")
        }));
        assert!(err.hints.iter().any(|hint| {
            hint.message
                .contains("homeboy cleanup artifacts --path <PATH>")
        }));
        assert!(err.hints.iter().any(|hint| {
            hint.message
                .contains("Active Homeboy checkout appears to be:")
        }));
    }

    #[test]
    fn self_artifact_manifest_resolves_homeboy_git_checkout() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"homeboy\"\n",
        )
        .expect("write manifest");
        fs::create_dir(tmp.path().join("src")).expect("source directory");
        fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").expect("binary source");
        init_git_repository(tmp.path());

        let root = validate_homeboy_manifest_dir(tmp.path()).expect("homeboy manifest");

        assert_eq!(root, tmp.path());
    }

    #[test]
    fn self_artifacts_cannot_be_combined_with_explicit_path() {
        let tmp = TempDir::new().expect("tempdir");
        let err = resolve_root(&ArtifactCleanupOptions {
            path: Some(tmp.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: true,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect_err("reject ambiguous cleanup root");

        assert_eq!(err.code, crate::ErrorCode::ValidationInvalidArgument);
    }

    #[test]
    fn cleanup_artifacts_outside_git_checkout_suggests_path_override() {
        let tmp = TempDir::new().expect("tempdir");
        let err = resolve_root(&ArtifactCleanupOptions {
            path: Some(tmp.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect_err("reject non-git cleanup root");

        assert_eq!(err.code, crate::ErrorCode::ValidationInvalidArgument);
        assert!(err.message.contains("not inside a git checkout"));
        assert!(err.message.contains("--path <PATH>"));
        assert!(err
            .hints
            .iter()
            .any(|hint| hint.message.contains("Run from a git checkout")));
    }

    #[test]
    fn detached_homeboy_temp_artifacts_are_detected_conservatively() {
        let temp_root = TempDir::new().expect("temp root");
        fs::create_dir_all(temp_root.path().join("homeboy-4483-target/debug"))
            .expect("mkdir target artifact");
        fs::create_dir_all(temp_root.path().join("homeboy-target-4318/debug"))
            .expect("mkdir target artifact");
        fs::create_dir_all(temp_root.path().join("homeboy-d6b2bc65-build"))
            .expect("mkdir build artifact");
        fs::create_dir_all(temp_root.path().join("homeboy-runtime-helper-path"))
            .expect("mkdir non-artifact temp");
        fs::create_dir_all(temp_root.path().join("homeboy-main-source-28703209"))
            .expect("mkdir source temp");
        fs::write(
            temp_root
                .path()
                .join("homeboy-main-source-28703209/Cargo.toml"),
            "[package]\nname = \"homeboy\"\n",
        )
        .expect("write source manifest");

        let candidates = self_temp_artifact_candidates(&ArtifactCleanupOptions {
            path: None,
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("temp artifact candidates");

        assert_eq!(candidates.len(), 3);
        assert!(candidates
            .iter()
            .any(|row| row.relative_path == "homeboy-4483-target"));
        assert!(candidates
            .iter()
            .any(|row| row.relative_path == "homeboy-target-4318"));
        assert!(candidates
            .iter()
            .any(|row| row.relative_path == "homeboy-d6b2bc65-build"));
        assert!(!candidates
            .iter()
            .any(|row| row.relative_path == "homeboy-runtime-helper-path"));
        assert!(!candidates
            .iter()
            .any(|row| row.relative_path == "homeboy-main-source-28703209"));
    }

    #[test]
    fn apply_removes_detached_temp_artifacts_from_explicit_temp_root() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        write_file(
            &temp_root.path().join("homeboy-4477-target/debug/homeboy"),
            "binary",
        );
        write_file(
            &temp_root
                .path()
                .join("homeboy-main-source-28703209/src/lib.rs"),
            "source",
        );

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("apply cleanup");

        assert!(output
            .candidates
            .iter()
            .any(|row| row.kind == "detached_homeboy_temp_artifact"
                && row.relative_path == "homeboy-4477-target"));
        assert!(!temp_root.path().join("homeboy-4477-target").exists());
        assert!(temp_root
            .path()
            .join("homeboy-main-source-28703209")
            .exists());
    }

    #[test]
    fn temp_homeboy_source_checkout_targets_are_detected_conservatively() {
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-source-28703209");
        write_file(&checkout.join("target/debug/homeboy"), "binary");

        let non_homeboy = temp_root.path().join("homeboy-runtime-helper-path");
        fs::create_dir_all(non_homeboy.join(".git")).expect("mkdir git");
        write_file(
            &non_homeboy.join("Cargo.toml"),
            "[package]\nname = \"other\"\n",
        );
        write_file(&non_homeboy.join("target/debug/other"), "binary");

        let candidates = self_temp_artifact_candidates(&ArtifactCleanupOptions {
            path: None,
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("temp artifact candidates");

        let candidate = candidates
            .iter()
            .find(|row| row.kind == "temp_homeboy_checkout_target")
            .expect("homeboy checkout target candidate");
        assert_eq!(candidate.worktree, checkout.to_string_lossy());
        assert_eq!(candidate.path, checkout.join("target").to_string_lossy());
        assert_eq!(candidate.relative_path, "target");
        assert_eq!(candidate.declared_by, "self_temp_root");
        assert!(!candidates
            .iter()
            .any(|row| row.worktree == non_homeboy.to_string_lossy()));
    }

    #[test]
    fn apply_removes_only_target_from_temp_homeboy_source_checkout() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-4447-upgrade-full");
        write_file(&checkout.join("target/debug/homeboy"), "binary");
        write_file(&checkout.join("src/lib.rs"), "changed source");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("apply cleanup");

        assert!(output.candidates.iter().any(|row| {
            row.kind == "temp_homeboy_checkout_target" && row.worktree == checkout.to_string_lossy()
        }));
        assert!(!checkout.join("target").exists());
        assert!(checkout.join(".git").exists());
        assert_eq!(
            fs::read_to_string(checkout.join("src/lib.rs")).expect("read source"),
            "changed source"
        );
    }

    #[test]
    fn temp_homeboy_checkout_target_honors_the_caller_age_gate() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-14394-age-gate");
        let target = checkout.join("target/debug/homeboy");
        write_file(&target, "binary");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            apply: true,
            temp_roots: vec![temp_root.path().to_path_buf()],
            min_age_days: Some(1),
            ..Default::default()
        })
        .expect("apply cleanup");

        assert!(target.exists(), "a recent temp target must be retained");
        assert!(output
            .candidates
            .iter()
            .all(|candidate| candidate.path != checkout.join("target").to_string_lossy()));
        assert!(output.skipped.iter().any(|row| {
            row.path == checkout.join("target").to_string_lossy()
                && row.reason.contains("1-day age gate")
        }));
    }

    #[test]
    fn aged_idle_temp_homeboy_checkout_target_is_removed_after_the_caller_age_gate() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-14394-aged-target");
        let target = checkout.join("target");
        let binary = target.join("debug/homeboy");
        let debug = target.join("debug");
        write_file(&binary, "binary");
        let old = SystemTime::now() - Duration::from_secs(2 * SECONDS_PER_DAY);
        for path in [&target, &debug, &binary] {
            fs::File::open(path)
                .expect("open target entry")
                .set_times(fs::FileTimes::new().set_modified(old))
                .expect("age target entry");
        }

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            apply: true,
            temp_roots: vec![temp_root.path().to_path_buf()],
            min_age_days: Some(1),
            ..Default::default()
        })
        .expect("apply cleanup");

        assert!(!target.exists(), "an aged idle temp target must be removed");
        assert!(output
            .applied
            .iter()
            .any(|row| row.path == target.to_string_lossy()));
    }

    #[cfg(unix)]
    #[test]
    fn temp_homeboy_checkout_target_with_a_held_lock_is_not_eligible_or_removed() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-14394-held-lock");
        let target = checkout.join("target");
        let lock = target.join("debug/.cargo-lock");
        write_file(&target.join("debug/homeboy"), "binary");
        write_file(&lock, "");
        let _held = active_build_lock_tests::hold(&lock);

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            apply: true,
            temp_roots: vec![temp_root.path().to_path_buf()],
            ..Default::default()
        })
        .expect("apply cleanup");

        assert!(target.exists(), "a locked temp target must survive cleanup");
        assert!(output
            .skipped
            .iter()
            .any(|row| row.path == target.to_string_lossy()
                && row.reason.starts_with("active_build:")));
    }

    #[cfg(unix)]
    #[test]
    fn apply_rechecks_a_late_cargo_lock_for_temp_homeboy_checkout_target() {
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-14394-late-lock");
        let target = checkout.join("target");
        let lock = target.join("debug/.cargo-lock");
        write_file(&target.join("debug/homeboy"), "binary");
        write_file(&lock, "");
        let candidate = self_temp_artifact_candidates(&ArtifactCleanupOptions {
            temp_roots: vec![temp_root.path().to_path_buf()],
            ..Default::default()
        })
        .expect("candidate discovery")
        .into_iter()
        .find(|candidate| candidate.kind == "temp_homeboy_checkout_target")
        .expect("temp target candidate");
        let mut held = None;

        let outcome = apply_artifact_candidate_with_before_remove(
            &candidate,
            &ActiveWorktrees::default(),
            "test-run",
            || held = Some(active_build_lock_tests::hold(&lock)),
        );

        assert!(matches!(
            outcome,
            ArtifactCleanupCandidateApplyOutcome::Skipped(reason) if reason.starts_with("active_build:")
        ));
        assert!(target.exists(), "a late lock must veto deletion");
        drop(held);
    }

    #[test]
    fn temp_homeboy_source_checkout_target_with_tracked_changes_is_skipped() {
        let temp_root = TempDir::new().expect("temp root");
        let checkout = temp_homeboy_checkout(temp_root.path(), "homeboy-main-4447-upgrade");
        write_file(
            &checkout.join("target/generated.rs"),
            "tracked target source",
        );
        git(&checkout, &["add", "target/generated.rs"]);

        let candidates = self_temp_artifact_candidates(&ArtifactCleanupOptions {
            path: None,
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("temp artifact candidates");

        assert!(!candidates
            .iter()
            .any(|row| row.kind == "temp_homeboy_checkout_target"));
    }

    #[test]
    fn partial_homeboy_temp_target_is_skipped_when_source_skeleton_has_content() {
        let temp_root = TempDir::new().expect("temp root");
        let partial = temp_root.path().join("homeboy-upgrade-sync-main");
        write_file(&partial.join("src/lib.rs"), "source");
        write_file(&partial.join("target/debug/homeboy"), "binary");

        let candidates = self_temp_artifact_candidates(&ArtifactCleanupOptions {
            path: None,
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("temp artifact candidates");

        assert!(!candidates
            .iter()
            .any(|row| row.kind == "partial_homeboy_temp_target"));
    }

    #[test]
    fn apply_removes_only_target_from_partial_homeboy_temp() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let temp_root = TempDir::new().expect("temp root");
        let partial = temp_root.path().join("homeboy-upgrade-sync-main");
        fs::create_dir_all(partial.join("src")).expect("mkdir src");
        write_file(&partial.join("target/debug/homeboy"), "binary");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: vec![temp_root.path().to_path_buf()],
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("apply cleanup");

        assert!(output.candidates.iter().any(|row| {
            row.kind == "partial_homeboy_temp_target" && row.worktree == partial.to_string_lossy()
        }));
        assert!(!partial.join("target").exists());
        assert!(partial.join("src").exists());
    }

    #[test]
    fn zero_candidate_dry_run_omits_continuation() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: false,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("dry-run cleanup");

        assert_eq!(output.candidate_count, 0);
        assert_eq!(output.remaining_count, 0);
        assert!(output.next_command.is_none());
        assert!(serde_json::to_value(output)
            .expect("serialize output")
            .get("next_command")
            .is_none());
    }

    #[test]
    fn exact_checkout_scope_keeps_dry_run_and_apply_off_sibling_worktrees() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let sibling_parent = TempDir::new().expect("sibling parent");
            let sibling = sibling_parent.path().join("artifact-worktree");
            git(repo.path(), &["worktree", "add", sibling.to_str().unwrap()]);
            write_file(&repo.path().join("target/debug/app"), "primary artifact");
            write_file(
                &sibling.join("node_modules/pkg/index.js"),
                &"dependency artifact".repeat(1024),
            );

            let options = ArtifactCleanupOptions {
                path: Some(repo.path().to_path_buf()),
                scope: ArtifactCleanupScope::ExactCheckout,
                apply: false,
                self_artifacts: false,
                temp_roots: Vec::new(),
                sort: ArtifactCleanupSort::Size,
                limit: Some(1),
                cursor: None,
                merged_only: false,
                min_age_days: None,
                include_active_worktrees: true,
                max_scan_duration: None,
            };
            let output = cleanup_artifacts(options.clone()).expect("dry-run cleanup");

            assert_eq!(output.mode, "dry_run");
            assert_eq!(output.scope, ArtifactCleanupScope::ExactCheckout);
            assert_eq!(output.worktree_count, 1);
            assert_eq!(output.applied_count, 0);
            assert_eq!(output.candidate_count, 1);
            assert_eq!(output.candidates[0].relative_path, "target");
            assert!(output.candidates[0]
                .worktree
                .ends_with(repo.path().file_name().unwrap().to_str().unwrap()));
            assert!(!output
                .candidates
                .iter()
                .any(|row| row.worktree.ends_with("artifact-worktree")));
            assert_eq!(
                serde_json::to_value(&output).expect("serialize output")["scope"],
                "exact_checkout"
            );
            assert!(repo.path().join("target/debug/app").exists());
            assert!(sibling.join("node_modules/pkg/index.js").exists());

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..options
            })
            .expect("apply cleanup");
            assert_eq!(output.scope, ArtifactCleanupScope::ExactCheckout);
            assert!(!repo.path().join("target").exists());
            assert!(
                sibling.join("node_modules/pkg/index.js").exists(),
                "apply must use the same exact-checkout scope as the dry run"
            );
        });
    }

    #[test]
    fn repository_worktrees_scope_discovers_sibling_artifacts() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        let sibling_parent = TempDir::new().expect("sibling parent");
        let sibling = sibling_parent.path().join("artifact-worktree");
        git(repo.path(), &["worktree", "add", sibling.to_str().unwrap()]);
        write_file(
            &sibling.join("node_modules/pkg/index.js"),
            "dependency artifact",
        );

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            scope: ArtifactCleanupScope::RepositoryWorktrees,
            ..dry_run_options(repo.path())
        })
        .expect("repository-wide dry run");

        assert_eq!(output.scope, ArtifactCleanupScope::RepositoryWorktrees);
        assert!(output
            .candidates
            .iter()
            .any(|row| row.worktree.ends_with("artifact-worktree")
                && row.relative_path == "node_modules"));
    }

    #[test]
    fn limit_applies_after_size_sort_and_removes_only_selected_artifacts() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        write_file(&repo.path().join("target/debug/app"), "small");
        write_file(&repo.path().join("dist/bundle.js"), &"m".repeat(256));
        write_file(
            &repo.path().join("node_modules/pkg/index.js"),
            &"l".repeat(1024),
        );

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Size,
            limit: Some(2),
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("apply cleanup");

        let paths: Vec<&str> = output
            .candidates
            .iter()
            .map(|row| row.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["node_modules", "dist"]);
        assert_eq!(output.candidate_count, 2);
        assert_eq!(output.applied_count, 2);
        assert_eq!(output.remaining_count, 1);
        assert!(output.next_command.is_some());
        assert!(!repo.path().join("node_modules").exists());
        assert!(!repo.path().join("dist").exists());
        assert!(repo.path().join("target/debug/app").exists());
    }

    #[test]
    fn apply_removes_declared_artifacts_only_and_preserves_dirty_source() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        write_file(&repo.path().join("target/debug/app"), "artifact");
        write_file(&repo.path().join("src/lib.rs"), "changed source");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("apply cleanup");

        assert_eq!(output.mode, "apply");
        assert_eq!(output.applied_count, 1);
        assert_eq!(output.remaining_count, 0);
        assert!(output.next_command.is_none());
        assert!(!repo.path().join("target").exists());
        assert_eq!(
            fs::read_to_string(repo.path().join("src/lib.rs")).expect("read source"),
            "changed source"
        );
        assert!(output.candidates.iter().any(|row| row.source_dirty));
    }

    #[test]
    fn apply_reports_remaining_and_cumulative_session_totals_across_retries() {
        let _home = crate::test_support::HomeGuard::new();
        let repo = git_repo();
        write_file(&repo.path().join("target/debug/app"), "first");

        let first = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("first apply cleanup");

        assert_eq!(
            first.summary.invocation_reclaimed_bytes,
            first.reclaimed_bytes
        );
        assert_eq!(first.summary.previous_session_reclaimed_bytes, 0);
        assert_eq!(first.summary.remaining_candidate_count, 0);
        assert_eq!(first.summary.remaining_candidate_bytes, 0);
        assert_eq!(
            first.summary.cumulative_session_reclaimed_bytes,
            first.reclaimed_bytes
        );

        write_file(&repo.path().join("node_modules/pkg/index.js"), "second");

        let second = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            merged_only: false,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
            cursor: None,
        })
        .expect("second apply cleanup");

        assert_eq!(
            second.summary.invocation_reclaimed_bytes,
            second.reclaimed_bytes
        );
        assert_eq!(
            second.summary.previous_session_reclaimed_bytes,
            first.summary.cumulative_session_reclaimed_bytes
        );
        assert_eq!(
            second.summary.cumulative_session_reclaimed_bytes,
            first.reclaimed_bytes + second.reclaimed_bytes
        );
        assert_eq!(second.summary.remaining_candidate_count, 0);
        assert_eq!(second.summary.remaining_candidate_bytes, 0);
        assert!(second.summary.session_state_path.is_some());
        assert_eq!(second.summary.session_state_error, None);
    }

    #[test]
    fn artifact_cleanup_reports_partial_removal_failures_without_aborting() {
        let candidates = vec![
            artifact_candidate("target"),
            artifact_candidate("dist"),
            artifact_candidate("node_modules"),
        ];
        let (applied, failed, skipped) = apply_artifact_candidates(&candidates, |candidate| {
            match candidate.relative_path.as_str() {
                "target" => ArtifactCleanupCandidateApplyOutcome::Applied(Box::new(applied_row(
                    candidate,
                    ArtifactCleanupDeletionProvenance {
                        run_ref: "homeboy://run/test".to_string(),
                        deleted_at: "2026-01-01T00:00:00Z".to_string(),
                        policy: "test".to_string(),
                        protection_decision: "test".to_string(),
                    },
                    None,
                ))),
                "dist" => ArtifactCleanupCandidateApplyOutcome::Failed(Error::internal_unexpected(
                    "remove failed",
                )),
                _ => ArtifactCleanupCandidateApplyOutcome::Skipped(
                    "artifact no longer exists after discovery".to_string(),
                ),
            }
        });

        assert_eq!(applied.len(), 1);
        assert_eq!(failed.len(), 1);
        assert_eq!(skipped.len(), 1);
        assert_eq!(failed[0].relative_path, "dist");
        assert_eq!(skipped[0].relative_path, "node_modules");
        assert_eq!(
            applied.len() + failed.len() + skipped.len(),
            candidates.len(),
            "every discovered candidate has an explicit final outcome"
        );
    }

    #[test]
    fn disappearing_candidate_is_skipped_and_not_counted_as_remaining() {
        let temp = TempDir::new().expect("tempdir");
        let artifact_path = temp.path().join("target");
        write_file(&artifact_path.join("debug/app"), "artifact");
        let mut candidate = artifact_candidate("target");
        candidate.path = artifact_path.to_string_lossy().to_string();

        let (applied, failed, skipped) =
            apply_artifact_candidates(std::slice::from_ref(&candidate), |candidate| {
                fs::remove_dir_all(&candidate.path).expect("external removal after discovery");
                apply_artifact_candidate(candidate, &ActiveWorktrees::default(), "test")
            });
        let (remaining_count, remaining_bytes) =
            remaining_candidate_totals(std::slice::from_ref(&candidate), true, None);

        assert!(applied.is_empty());
        assert!(failed.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, candidate.path);
        assert_eq!(
            skipped[0].reason,
            "artifact no longer exists after discovery"
        );
        assert_eq!(remaining_count, 0);
        assert_eq!(remaining_bytes, 0);
    }

    #[test]
    fn artifact_directory_removal_retries_transient_non_empty_errors() {
        let artifact = PathBuf::from("target");
        let mut attempts = 0;
        let mut sleeps = Vec::new();

        remove_artifact_directory_with(
            &artifact,
            |_| {
                attempts += 1;
                if attempts == 1 {
                    Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty))
                } else {
                    Ok(())
                }
            },
            |duration| sleeps.push(duration),
        )
        .expect("transient non-empty directory removal should retry");

        assert_eq!(attempts, 2);
        assert_eq!(sleeps, vec![ARTIFACT_DIR_REMOVE_RETRY_DELAY]);
    }

    #[test]
    fn artifact_directory_removal_reports_persistent_non_empty_errors() {
        let artifact = PathBuf::from("target");
        let mut attempts = 0;

        let err = remove_artifact_directory_with(
            &artifact,
            |_| {
                attempts += 1;
                Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty))
            },
            |_| {},
        )
        .expect_err("persistent non-empty directory removal should fail");

        assert_eq!(attempts, ARTIFACT_DIR_REMOVE_ATTEMPTS);
        assert_eq!(err.code, crate::ErrorCode::InternalIoError);
    }

    #[test]
    fn artifact_directory_removal_tolerates_already_removed_artifact() {
        let artifact = PathBuf::from("target");

        remove_artifact_directory_with(
            &artifact,
            |_| Err(io::Error::from(io::ErrorKind::NotFound)),
            |_| {},
        )
        .expect("already removed artifact should be treated as removed");
    }

    #[test]
    fn branch_is_merged_detects_ancestor_and_unmerged_worktrees() {
        // upstream "remote" repo
        let remote = TempDir::new().expect("remote");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let remote_url = remote.path().to_string_lossy().to_string();

        let merged = git_repo();
        assert!(
            !branch_is_merged(merged.path()),
            "a branch without an upstream is never merged"
        );
        git(merged.path(), &["remote", "add", "origin", &remote_url]);
        git(merged.path(), &["push", "-u", "origin", "main"]);
        // No commits ahead of upstream → merged (ancestor case).
        assert!(branch_is_merged(merged.path()));

        // Add a local commit that has not been pushed → not merged.
        write_file(&merged.path().join("src/feature.rs"), "feature");
        git(merged.path(), &["add", "src/feature.rs"]);
        git(
            merged.path(),
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "unmerged feature",
            ],
        );
        assert!(!branch_is_merged(merged.path()));
    }

    #[test]
    fn merged_only_preserves_unmerged_worktree_target() {
        // Applying cleanup records an observation run; keep it out of other tests' homes.
        let _home = crate::test_support::HomeGuard::new();
        let remote = TempDir::new().expect("remote");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let remote_url = remote.path().to_string_lossy().to_string();

        let repo = git_repo();
        git(repo.path(), &["remote", "add", "origin", &remote_url]);
        git(repo.path(), &["push", "-u", "origin", "main"]);

        // Local unmerged commit → branch is ahead of upstream.
        write_file(&repo.path().join("src/feature.rs"), "feature");
        git(repo.path(), &["add", "src/feature.rs"]);
        git(
            repo.path(),
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "unmerged feature",
            ],
        );
        write_file(&repo.path().join("target/debug/app"), "artifact");

        let output = cleanup_artifacts(ArtifactCleanupOptions {
            path: Some(repo.path().to_path_buf()),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: Vec::new(),
            sort: ArtifactCleanupSort::Discovery,
            limit: None,
            cursor: None,
            merged_only: true,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
        })
        .expect("merged-only cleanup");

        assert_eq!(output.applied_count, 0, "unmerged target must be preserved");
        assert!(repo.path().join("target/debug/app").exists());
        assert!(output.skipped.iter().any(|row| {
            row.relative_path == "target" && row.reason.contains("not merged into its upstream")
        }));
        assert_eq!(output.remaining_count, 0);
        assert!(output.next_command.is_none());
    }

    #[test]
    fn merged_only_reclaims_merged_worktree_target() {
        crate::test_support::with_isolated_home(|_| {
            let remote = TempDir::new().expect("remote");
            git(remote.path(), &["init", "--bare", "-b", "main"]);
            let remote_url = remote.path().to_string_lossy().to_string();

            let repo = git_repo();
            git(repo.path(), &["remote", "add", "origin", &remote_url]);
            git(repo.path(), &["push", "-u", "origin", "main"]);

            // Branch tip equals upstream → merged. Leftover target/ should be reclaimed.
            write_file(&repo.path().join("target/debug/app"), "artifact");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                path: Some(repo.path().to_path_buf()),
                scope: ArtifactCleanupScope::ExactCheckout,
                apply: true,
                self_artifacts: false,
                temp_roots: Vec::new(),
                sort: ArtifactCleanupSort::Discovery,
                limit: None,
                cursor: None,
                merged_only: true,
                min_age_days: None,
                include_active_worktrees: false,
                max_scan_duration: None,
            })
            .expect("merged-only cleanup");

            assert!(output.applied_count >= 1, "merged target must be reclaimed");
            assert!(!repo.path().join("target").exists());
        });
    }

    #[test]
    fn artifact_cleanup_preview_apply_command_preserves_reviewed_scope() {
        let options = ArtifactCleanupOptions {
            path: Some(PathBuf::from("/tmp/review scope")),
            scope: ArtifactCleanupScope::ExactCheckout,
            apply: true,
            self_artifacts: false,
            temp_roots: vec![
                PathBuf::from("/tmp/first root"),
                PathBuf::from("/tmp/second"),
            ],
            sort: ArtifactCleanupSort::Size,
            limit: Some(7),
            cursor: None,
            merged_only: true,
            min_age_days: None,
            include_active_worktrees: false,
            max_scan_duration: None,
        };

        assert_eq!(
            artifact_cleanup_apply_command(&options, None),
            "homeboy cleanup artifacts --path '/tmp/review scope' --temp-root '/tmp/first root' --temp-root /tmp/second --sort size --limit 7 --merged-only --apply"
        );

        let repository_options = ArtifactCleanupOptions {
            scope: ArtifactCleanupScope::RepositoryWorktrees,
            ..options.clone()
        };
        assert!(
            artifact_cleanup_apply_command(&repository_options, None).contains("--all-worktrees")
        );

        assert_eq!(
            artifact_cleanup_apply_command(&ArtifactCleanupOptions {
                path: None,
                self_artifacts: true,
                ..options
            }, None),
            "homeboy cleanup artifacts --self --temp-root '/tmp/first root' --temp-root /tmp/second --sort size --limit 7 --merged-only --apply"
        );
    }

    fn git_repo() -> TempDir {
        let repo = TempDir::new().expect("repo tempdir");
        git(repo.path(), &["init", "-b", "main"]);
        write_file(&repo.path().join("src/lib.rs"), "source");
        write_file(
            &repo.path().join("homeboy.json"),
            r#"{"artifact_cleanup_paths":["target","node_modules","dist"]}"#,
        );
        write_file(
            &repo.path().join(".gitignore"),
            "target/\n.cargo-target/\nnode_modules/\ndist/\n",
        );
        git(
            repo.path(),
            &["add", "src/lib.rs", "homeboy.json", ".gitignore"],
        );
        git(
            repo.path(),
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        repo
    }

    fn init_git_repository(path: &Path) {
        git(path, &["init", "-b", "main"]);
    }

    fn temp_homeboy_checkout(temp_root: &Path, name: &str) -> PathBuf {
        let checkout = temp_root.join(name);
        fs::create_dir_all(&checkout).expect("mkdir checkout");
        git(&checkout, &["init", "-b", "main"]);
        git(
            &checkout,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Extra-Chill/homeboy.git",
            ],
        );
        write_file(
            &checkout.join("Cargo.toml"),
            "[package]\nname = \"homeboy\"\n",
        );
        write_file(&checkout.join("src/lib.rs"), "source");
        git(&checkout, &["add", "Cargo.toml", "src/lib.rs"]);
        git(
            &checkout,
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        checkout
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir parent");
        fs::write(path, content).expect("write file");
    }

    fn artifact_candidate(relative_path: &str) -> ArtifactCleanupCandidate {
        ArtifactCleanupCandidate {
            worktree: "/repo".to_string(),
            path: format!("/repo/{relative_path}"),
            relative_path: relative_path.to_string(),
            kind: "artifact".to_string(),
            declared_by: "test".to_string(),
            category: LEGACY_ARTIFACT_CATEGORY.to_string(),
            size_bytes: 1,
            allocated_bytes: 512,
            usage_measurement: USAGE_MEASURED.to_string(),
            age_seconds: Some(0),
            liveness: LIVENESS_IDLE.to_string(),
            readiness: READINESS_REBUILD_ON_DEMAND.to_string(),
            rehydrate_command: None,
            source_dirty: false,
            unpushed_commits: false,
            pressure_eligible: false,
            age_gate_days: None,
        }
    }

    use crate::test_support::run_git_command as git;

    #[test]
    fn repository_limit_pages_every_artifact_for_size_sort_without_mutating_dry_runs() {
        crate::test_support::with_isolated_home(|_| {
            // Worktrees reach cleanup in path order, the cursor order (see
            // `discover_worktrees`). Random tempdir names must not invert it.
            let (first, second) = {
                let (left, right) = (git_repo(), git_repo());
                if left.path() < right.path() {
                    (left, right)
                } else {
                    (right, left)
                }
            };
            write_file(&first.path().join("target/first"), "artifact");
            write_file(
                &first.path().join("node_modules/first"),
                "artifact artifact",
            );
            write_file(
                &first.path().join("dist/first"),
                "artifact artifact artifact",
            );
            write_file(&second.path().join("target/second"), "artifact");
            let worktrees = vec![
                WorktreeInfo {
                    path: first.path().to_path_buf(),
                },
                WorktreeInfo {
                    path: second.path().to_path_buf(),
                },
            ];
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                sort: ArtifactCleanupSort::Size,
                limit: Some(1),
                ..ArtifactCleanupOptions::default()
            };

            let first_page = cleanup_artifacts_in_worktrees(
                first.path().to_path_buf(),
                worktrees.clone(),
                &options,
                false,
                Vec::new(),
                ArtifactInventoryBounds::default(),
            )
            .expect("bounded first page");
            assert_eq!(first_page.inspected_count, 1);
            assert!(!first_page.scan_complete);
            assert_eq!(
                first_page
                    .next_cursor
                    .as_ref()
                    .map(|cursor| cursor.worktree.as_str()),
                Some(first.path().to_string_lossy().as_ref())
            );
            assert_eq!(
                first_page
                    .next_cursor
                    .as_ref()
                    .and_then(|cursor| cursor.next_relative_path.as_deref()),
                Some("node_modules")
            );
            assert_eq!(first_page.candidates.len(), 1);
            assert!(!first_page
                .next_command
                .as_deref()
                .unwrap_or_default()
                .contains("--apply"));

            let mut cursor = first_page.next_cursor.clone();
            let mut paths = first_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<Vec<_>>();
            for _ in 0..3 {
                let page = cleanup_artifacts_in_worktrees(
                    first.path().to_path_buf(),
                    worktrees.clone(),
                    &ArtifactCleanupOptions {
                        cursor: cursor.clone(),
                        ..options.clone()
                    },
                    false,
                    Vec::new(),
                    ArtifactInventoryBounds::default(),
                )
                .expect("resumed page");
                paths.extend(
                    page.candidates
                        .iter()
                        .map(|candidate| candidate.path.clone()),
                );
                cursor = page.next_cursor;
            }
            assert!(cursor.is_none());
            assert_eq!(paths.len(), 4);
            assert!(paths.iter().any(|path| path.ends_with("node_modules")));
            assert!(paths.iter().any(|path| path.ends_with("dist")));
            assert_eq!(
                paths.iter().filter(|path| path.ends_with("target")).count(),
                2
            );
            assert!(first.path().join("target").exists());

            let cursor_json = serde_json::to_string(
                first_page
                    .next_cursor
                    .as_ref()
                    .expect("continuation cursor"),
            )
            .expect("cursor JSON");
            assert_eq!(
                parse_artifact_cleanup_cursor(&cursor_json).expect("parse serialized cursor"),
                first_page.next_cursor.clone().expect("continuation cursor")
            );

            let changed_filters = cleanup_artifacts_in_worktrees(
                first.path().to_path_buf(),
                worktrees,
                &ArtifactCleanupOptions {
                    cursor: first_page.next_cursor,
                    merged_only: true,
                    ..options
                },
                false,
                Vec::new(),
                ArtifactInventoryBounds::default(),
            );
            assert!(changed_filters.is_err());
        });
    }

    #[test]
    fn bounded_measurement_resumes_one_large_declaration_without_losing_its_candidate() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            let depth = 24usize;
            let mut leaf = repo.path().join("target");
            for index in 0..depth {
                leaf.push(format!("nested-{index}"));
            }
            write_file(&leaf.join("artifact"), "largest");
            let worktrees = vec![WorktreeInfo {
                path: repo.path().to_path_buf(),
            }];
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                sort: ArtifactCleanupSort::Size,
                ..ArtifactCleanupOptions::default()
            };
            let mut cursor = None;
            let mut completed = None;
            // One filesystem node is measured per pass. A depth-N tree has its
            // root, N directories, and one file, so N + 2 passes is a strict
            // worst-case bound including the final candidate-reporting pass.
            for _ in 0..=depth + 1 {
                let page = cleanup_artifacts_in_worktrees(
                    repo.path().to_path_buf(),
                    worktrees.clone(),
                    &ArtifactCleanupOptions {
                        cursor: cursor.clone(),
                        ..options.clone()
                    },
                    false,
                    Vec::new(),
                    ArtifactInventoryBounds {
                        measurement_step_limit: Some(1),
                        ..ArtifactInventoryBounds::default()
                    },
                )
                .expect("bounded measurement page");
                if page.scan_complete {
                    completed = Some(page);
                    break;
                }
                let next = page.next_cursor.expect("measurement continuation");
                assert_eq!(next.next_relative_path.as_deref(), Some("target"));
                assert!(
                    next.measurement_ref.is_some(),
                    "inner-tree progress is durable"
                );
                assert!(next.measurement_checksum.is_some());
                cursor = Some(
                    parse_artifact_cleanup_cursor(
                        &serde_json::to_string(&next).expect("serialize continuation cursor"),
                    )
                    .expect("parse continuation cursor"),
                );
            }
            let completed = completed.expect("one declaration must finish in the node bound");
            assert_eq!(completed.candidate_count, 1);
            assert_eq!(completed.candidates[0].relative_path, "target");
            assert_eq!(completed.candidates[0].size_bytes, 7);
            assert_eq!(completed.candidates[0].usage_measurement, USAGE_MEASURED);
            assert!(completed.next_cursor.is_none());
        });
    }

    #[test]
    fn broad_measurement_checkpoint_keeps_cursor_bounded_and_is_removed_after_resume() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            for index in 0..512 {
                write_file(
                    &repo.path().join(format!("target/sibling-{index}/artifact")),
                    "artifact",
                );
            }
            let worktrees = vec![WorktreeInfo {
                path: repo.path().to_path_buf(),
            }];
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                ..ArtifactCleanupOptions::default()
            };

            let first = cleanup_artifacts_in_worktrees(
                repo.path().to_path_buf(),
                worktrees.clone(),
                &options,
                false,
                Vec::new(),
                ArtifactInventoryBounds {
                    measurement_step_limit: Some(1),
                    ..ArtifactInventoryBounds::default()
                },
            )
            .expect("first bounded measurement page");
            let cursor = first.next_cursor.expect("measurement continuation");
            let cursor_json = serde_json::to_string(&cursor).expect("serialize bounded cursor");
            assert!(
                cursor_json.len() < 512,
                "cursor must not contain every sibling"
            );
            let checkpoint_path = artifact_measurement_checkpoint_path(
                repo.path(),
                cursor
                    .measurement_ref
                    .as_deref()
                    .expect("checkpoint reference"),
                false,
            )
            .expect("checkpoint path");
            assert!(
                checkpoint_path.exists(),
                "frontier checkpoint was atomically published"
            );

            let expired = cleanup_artifacts_in_worktrees(
                repo.path().to_path_buf(),
                worktrees.clone(),
                &ArtifactCleanupOptions {
                    cursor: Some(
                        parse_artifact_cleanup_cursor(&cursor_json).expect("cursor round trip"),
                    ),
                    ..options.clone()
                },
                false,
                Vec::new(),
                ArtifactInventoryBounds {
                    deadline: Some(Instant::now()),
                    ..ArtifactInventoryBounds::default()
                },
            )
            .expect("expired continuation keeps its frontier");
            let cursor = expired.next_cursor.expect("continued checkpoint");
            assert!(cursor.measurement_ref.is_some());
            assert!(
                !checkpoint_path.exists(),
                "the consumed checkpoint must be replaced, not retained"
            );

            let resumed = cleanup_artifacts_in_worktrees(
                repo.path().to_path_buf(),
                worktrees,
                &ArtifactCleanupOptions {
                    cursor: Some(cursor),
                    ..options
                },
                false,
                Vec::new(),
                ArtifactInventoryBounds::default(),
            )
            .expect("resume broad measurement");
            assert!(resumed.scan_complete);
            assert_eq!(resumed.candidate_count, 1);
            assert!(
                !checkpoint_path.exists(),
                "a consumed checkpoint must not remain reachable after completion"
            );
        });
    }

    /// #16293: a worktree whose artifact subtree cannot be measured within a
    /// single pass's scan budget must still converge. Each continuation pass
    /// persists its measurement frontier and applies the candidate as soon as
    /// its walk completes, so the position staying on `target` while the
    /// frontier advances is expected; what must never happen is a pass that
    /// re-emits the same frontier and reclaims nothing forever.
    #[test]
    fn oversized_subtree_converges_under_a_one_step_scan_budget_and_reclaims() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            const PACKAGES: usize = 6;
            let mut expected_bytes = 0u64;
            for index in 0..PACKAGES {
                let content = format!("artifact-{index}");
                write_file(
                    &repo.path().join(format!("target/pkg-{index}/artifact")),
                    &content,
                );
                expected_bytes += content.len() as u64;
            }
            let worktrees = vec![WorktreeInfo {
                path: repo.path().to_path_buf(),
            }];
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                apply: true,
                ..ArtifactCleanupOptions::default()
            };

            // One filesystem entry is measured per pass, so the subtree's
            // walk can never finish inside a single pass's budget.
            let mut cursor = None;
            let mut passes = 0usize;
            let completed = loop {
                let page = cleanup_artifacts_in_worktrees(
                    repo.path().to_path_buf(),
                    worktrees.clone(),
                    &ArtifactCleanupOptions {
                        cursor: cursor.clone(),
                        ..options.clone()
                    },
                    false,
                    Vec::new(),
                    ArtifactInventoryBounds {
                        measurement_step_limit: Some(1),
                        ..ArtifactInventoryBounds::default()
                    },
                )
                .expect("bounded apply pass");
                passes += 1;
                assert!(
                    passes <= 2 * PACKAGES + 3,
                    "continuation passes did not converge in a bounded number"
                );
                if page.scan_complete {
                    break page;
                }
                let next = page.next_cursor.expect("measurement continuation");
                assert_eq!(next.worktree, worktrees[0].path.to_string_lossy());
                assert_eq!(next.next_relative_path.as_deref(), Some("target"));
                cursor = Some(
                    parse_artifact_cleanup_cursor(
                        &serde_json::to_string(&next).expect("serialize continuation cursor"),
                    )
                    .expect("parse continuation cursor"),
                );
            };

            assert_eq!(completed.candidate_count, 1);
            assert_eq!(completed.candidates[0].relative_path, "target");
            assert_eq!(completed.applied_count, 1);
            assert_eq!(completed.reclaimed_bytes, expected_bytes);
            assert!(completed.next_cursor.is_none());
            assert!(
                !repo.path().join("target").exists(),
                "the oversized subtree must be reclaimed once measured"
            );
        });
    }

    /// #16293: a pass whose entire budget is spent before its scan begins —
    /// the Git safety work ahead of a huge subtree — must still advance the
    /// persisted measurement frontier instead of re-emitting an unchanged
    /// cursor, so repeated continuations converge instead of looping.
    #[test]
    fn expired_pass_budget_still_advances_the_measurement_frontier() {
        crate::test_support::with_isolated_home(|_| {
            let repo = git_repo();
            const PACKAGES: usize = 4;
            for index in 0..PACKAGES {
                write_file(
                    &repo.path().join(format!("target/pkg-{index}/artifact")),
                    "artifact",
                );
            }
            let options = ArtifactCleanupOptions {
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                path: Some(repo.path().to_path_buf()),
                max_scan_duration: Some(Duration::ZERO),
                ..ArtifactCleanupOptions::default()
            };

            let mut cursor = None;
            let mut completed = None;
            for pass in 0..=(2 * PACKAGES + 3) {
                let page = cleanup_artifacts(ArtifactCleanupOptions {
                    cursor: cursor.clone(),
                    ..options.clone()
                })
                .expect("expired-budget pass");
                if page.scan_complete {
                    completed = Some(page);
                    break;
                }
                assert!(
                    pass < 2 * PACKAGES + 3,
                    "an expired budget must still converge across continuation passes"
                );
                let next = page.next_cursor.expect("continuation cursor");
                assert!(
                    next.measurement_ref.is_some(),
                    "each continuation pass must persist its measurement frontier"
                );
                cursor = Some(next);
            }
            let completed = completed.expect("expired-budget continuations must converge");
            assert_eq!(completed.candidate_count, 1);
            assert_eq!(completed.candidates[0].relative_path, "target");
            assert_eq!(
                completed.candidates[0].size_bytes,
                "artifact".len() as u64 * PACKAGES as u64
            );
            assert!(completed.next_cursor.is_none());
        });
    }

    #[test]
    fn apply_rechecks_an_age_gated_artifact_after_new_work_appears() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            let artifact = repo.path().join("target/debug/app");
            write_file(&artifact, "old artifact");
            let old = SystemTime::now() - Duration::from_secs(2 * SECONDS_PER_DAY);
            for path in [
                &artifact,
                &repo.path().join("target/debug"),
                &repo.path().join("target"),
            ] {
                fs::File::open(path)
                    .expect("open old artifact path")
                    .set_times(fs::FileTimes::new().set_modified(old))
                    .expect("age artifact path");
            }
            let scan = collect_worktree_candidates(
                &WorktreeInfo {
                    path: repo.path().to_path_buf(),
                },
                &ArtifactCleanupOptions {
                    min_age_days: Some(1),
                    ..ArtifactCleanupOptions::default()
                },
                &ActiveWorktrees::default(),
                None,
                None,
                None,
                None,
            )
            .expect("discover old candidate");
            let candidate = scan.candidates.into_iter().next().expect("old candidate");
            write_file(&artifact, "new artifact");

            let outcome =
                apply_artifact_candidate(&candidate, &ActiveWorktrees::default(), "test-run");

            assert!(matches!(
                outcome,
                ArtifactCleanupCandidateApplyOutcome::Skipped(reason)
                    if reason.contains("age gate after discovery")
            ));
            assert!(
                artifact.exists(),
                "new work must not be removed from a stale snapshot"
            );
        });
    }

    #[test]
    fn one_invalid_worktree_does_not_block_cleanup_of_valid_worktrees() {
        // Batch with a valid git worktree (declaring a target/ artifact) plus a
        // stale non-Git worktree. The valid worktree must still yield a
        // candidate, and the invalid one must be reported as skipped -- not
        // abort the whole batch.
        let valid = git_repo();
        write_file(&valid.path().join("target/debug/build.o"), "artifact bytes");
        let invalid = TempDir::new().expect("non-git dir");

        let output = cleanup_artifacts_in_worktrees(
            valid.path().to_path_buf(),
            vec![
                WorktreeInfo {
                    path: valid.path().to_path_buf(),
                },
                WorktreeInfo {
                    path: invalid.path().to_path_buf(),
                },
            ],
            &ArtifactCleanupOptions::default(),
            false,
            Vec::new(),
            ArtifactInventoryBounds::default(),
        )
        .expect("batch must not abort on one bad worktree");

        assert!(
            output
                .candidates
                .iter()
                .any(|candidate| candidate.relative_path == "target"),
            "valid worktree's target/ artifact should be a candidate: {:?}",
            output.candidates
        );
        assert!(
            output
                .skipped
                .iter()
                .any(|skip| skip.worktree == invalid.path().to_string_lossy()
                    && skip.reason.contains("could not be inspected")),
            "invalid worktree should be reported as skipped: {:?}",
            output.skipped
        );
    }

    /// Install an extension whose only capability is artifact cleanup. Keeps the
    /// fixture focused on the declaration contract under test.
    fn install_artifact_cleanup_extension(id: &str, declarations: serde_json::Value) {
        let mut manifest: homeboy_extension_contract::ExtensionManifest =
            serde_json::from_value(serde_json::json!({
                "name": "Fixture",
                "version": "1.0.0",
                "artifact_cleanup": { "declarations": declarations },
            }))
            .expect("fixture manifest parses");
        manifest.id = id.to_string();
        crate::config::save(&manifest).expect("save fixture extension");
    }

    /// A declaration for a reinstallable dependency tree resolved beside a
    /// marker file, with rehydration guidance attached.
    fn dependency_tree_declaration(nested: bool) -> serde_json::Value {
        serde_json::json!([{
            "id": "dependency-tree",
            "category": "dependencies",
            "path": "deps",
            "scopes": [{ "manifest_files": ["scope.marker"], "nested": nested }],
            "rehydrate_command": "fixture install",
        }])
    }

    /// Repo whose declared artifact trees are ignored, which is the normal shape
    /// for reconstructable output.
    fn repo_with_ignored_artifacts() -> TempDir {
        let repo = TempDir::new().expect("repo tempdir");
        git(repo.path(), &["init", "-b", "main"]);
        write_file(&repo.path().join("src/lib.rs"), "source");
        write_file(&repo.path().join("scope.marker"), "{}");
        write_file(
            &repo.path().join(".gitignore"),
            "deps/\npackaged/\ntarget/\n.cargo-target/\n",
        );
        git(
            repo.path(),
            &["add", "src/lib.rs", "scope.marker", ".gitignore"],
        );
        git(
            repo.path(),
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        repo
    }

    /// Commit everything Git is willing to track. Declared artifact trees stay
    /// ignored, so this leaves the fixture with no untracked work.
    fn commit_all(repo: &Path) {
        git(repo, &["add", "-A"]);
        git(
            repo,
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "fixture",
            ],
        );
    }

    fn register_active_task_worktree(path: &Path) {
        crate::worktree::record_active_for_test("fixture-active", path);
    }

    fn dry_run_options(repo: &Path) -> ArtifactCleanupOptions {
        ArtifactCleanupOptions {
            path: Some(repo.to_path_buf()),
            ..Default::default()
        }
    }

    #[test]
    fn extension_declarations_resolve_beside_supported_install_scopes_only() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(true));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");
            write_file(&repo.path().join("modules/alpha/scope.marker"), "{}");
            write_file(
                &repo.path().join("modules/alpha/deps/index.txt"),
                "installed",
            );
            // No marker here, so this tree is not an install scope the
            // extension supports and must not be resolved.
            write_file(
                &repo.path().join("modules/beta/deps/index.txt"),
                "installed",
            );
            commit_all(repo.path());

            let output = cleanup_artifacts(dry_run_options(repo.path())).expect("dry run");

            let paths: Vec<_> = output
                .candidates
                .iter()
                .map(|row| row.relative_path.clone())
                .collect();
            assert!(paths.contains(&"deps".to_string()));
            assert!(paths.contains(&"modules/alpha/deps".to_string()));
            assert!(!paths.contains(&"modules/beta/deps".to_string()));
            assert!(repo.path().join("deps/package/index.txt").exists());
        });
    }

    #[test]
    fn extension_declarations_report_owner_category_and_rehydration_guidance() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");

            let output = cleanup_artifacts(dry_run_options(repo.path())).expect("dry run");

            let candidate = output
                .candidates
                .iter()
                .find(|row| row.relative_path == "deps")
                .expect("declared dependency tree is a candidate");
            assert_eq!(candidate.declared_by, "extension:fixture");
            assert_eq!(candidate.kind, "dependency-tree");
            assert_eq!(candidate.category, "dependencies");
            assert_eq!(candidate.readiness, READINESS_REHYDRATION_REQUIRED);
            assert_eq!(
                candidate.rehydrate_command.as_deref(),
                Some("fixture install")
            );
            assert!(candidate.age_seconds.is_some());
            assert!(candidate.allocated_bytes > 0);

            let summary = output
                .worktrees
                .first()
                .expect("per-worktree summary is reported");
            assert_eq!(summary.rehydrate_commands, vec!["fixture install"]);
            assert_eq!(
                summary.estimated_allocated_bytes,
                output.estimated_allocated_bytes
            );
            assert_eq!(summary.reclaimed_bytes, 0);
        });
    }

    #[test]
    fn release_assets_are_reported_but_never_removed() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension(
                "fixture",
                serde_json::json!([{
                    "id": "packaged-output",
                    "category": "release_asset",
                    "path": "packaged",
                }]),
            );
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("packaged/bundle.bin"), "deployable");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output
                .candidates
                .iter()
                .all(|row| row.relative_path != "packaged"));
            let skip = output
                .skipped
                .iter()
                .find(|row| row.relative_path == "packaged")
                .expect("release asset is reported as skipped");
            assert_eq!(skip.category, "release_asset");
            assert_eq!(skip.declared_by, "extension:fixture");
            assert!(skip.reason.contains("release asset"));
            assert!(repo.path().join("packaged/bundle.bin").exists());
        });
    }

    #[test]
    fn age_gate_protects_recently_written_artifacts() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                min_age_days: Some(7),
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output.candidates.is_empty());
            assert!(output
                .skipped
                .iter()
                .any(|row| row.relative_path == "deps" && row.reason.contains("7-day age gate")));
            assert!(repo.path().join("deps/package/index.txt").exists());
        });
    }

    #[test]
    fn unreadable_artifact_age_fails_the_gate() {
        assert!(!meets_age_gate(None, 1));
        assert!(!meets_age_gate(Some(SECONDS_PER_DAY - 1), 1));
        assert!(meets_age_gate(Some(SECONDS_PER_DAY), 1));
        assert!(meets_age_gate(Some(0), 0));
    }

    #[test]
    fn declaration_age_floor_composes_with_the_caller_gate() {
        assert_eq!(effective_min_age_days(None, Some(3)), Some(3));
        assert_eq!(effective_min_age_days(Some(9), Some(3)), Some(9));
        assert_eq!(effective_min_age_days(Some(1), Some(3)), Some(3));
    }

    #[test]
    fn active_task_worktrees_protect_extension_declared_artifacts() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");
            write_file(&repo.path().join("target/debug/build.o"), "artifact");
            register_active_task_worktree(repo.path());

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output
                .skipped
                .iter()
                .any(|row| row.relative_path == "deps"
                    && row.reason.contains("active task worktree")));
            assert!(repo.path().join("deps/package/index.txt").exists());
            assert_eq!(
                output.worktrees[0].liveness, LIVENESS_ACTIVE,
                "liveness state is reported for the checkout"
            );
            assert!(
                repo.path().join("target").exists(),
                "active worktrees protect built-in Cargo targets"
            );

            crate::worktree::remove_record_for_test("fixture-active");
            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("cleanup after task worktree activity ends");
            let target = output
                .applied
                .iter()
                .find(|row| row.relative_path == "target")
                .expect("target becomes eligible after activity ends");
            assert!(!repo.path().join("target").exists());
            assert!(target.provenance.run_ref.starts_with("homeboy://run/"));
            assert_eq!(
                target.provenance.protection_decision,
                "no registered active task worktree"
            );

            let run_id = target
                .provenance
                .run_ref
                .strip_prefix("homeboy://run/")
                .expect("run reference format");
            let run = crate::observation::ObservationStore::open_readonly()
                .expect("open cleanup provenance store")
                .get_run(run_id)
                .expect("read cleanup run")
                .expect("cleanup run exists");
            assert_eq!(run.kind, "cleanup.artifacts");
            assert_eq!(
                run.metadata_json["cleanup"]["applied"][0]["path"],
                target.path
            );
            assert_eq!(
                run.metadata_json["cleanup"]["applied"][0]["provenance"]["run_ref"],
                target.provenance.run_ref
            );
        });
    }

    /// A clean checkout whose branch is pushed to a bare `origin`, holding a
    /// Cargo `target/` tagged with `CACHEDIR.TAG`.
    fn pushed_checkout_with_cargo_target() -> (TempDir, TempDir) {
        let repo = repo_with_ignored_artifacts();
        let origin = TempDir::new().expect("origin tempdir");
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        let origin_path = origin.path().display().to_string();
        git(repo.path(), &["remote", "add", "origin", &origin_path]);
        git(repo.path(), &["push", "-u", "origin", "main"]);
        write_file(
            &repo.path().join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        write_file(&repo.path().join("target/debug/app"), "build output");
        (repo, origin)
    }

    #[test]
    fn cleanup_reclaims_target_of_finished_cook_worktree_without_live_owner() {
        crate::test_support::with_isolated_home(|_| {
            let (repo, _origin) = pushed_checkout_with_cargo_target();
            crate::worktree::record_finalized_for_test(
                "fixture-finished",
                repo.path(),
                "run-finished",
                "succeeded",
            );

            let plan = cleanup_artifacts(dry_run_options(repo.path())).expect("dry run");
            assert!(
                plan.candidates
                    .iter()
                    .any(|row| row.relative_path == "target"),
                "a finished Cook worktree with no live owner plans its target: {:?}",
                plan.skipped
            );
            assert_eq!(plan.worktrees[0].liveness, LIVENESS_IDLE);

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");
            assert!(output
                .applied
                .iter()
                .any(|row| row.relative_path == "target"));
            assert!(!repo.path().join("target").exists());
            assert_eq!(
                crate::worktree::read_record_for_test("fixture-finished").state,
                crate::worktree::TaskWorktreeState::Terminal,
                "cleanup settles the finished record out of active"
            );
        });
    }

    #[test]
    fn cleanup_keeps_target_of_finished_worktree_whose_run_is_live() {
        crate::test_support::with_isolated_home(|_| {
            let (repo, _origin) = pushed_checkout_with_cargo_target();
            crate::worktree::record_finalized_for_test(
                "fixture-live",
                repo.path(),
                "run-live",
                "succeeded",
            );
            crate::worktree::register_live_owner_for_test("fixture-live", "run-live");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output
                .skipped
                .iter()
                .any(|row| row.relative_path == "target"
                    && row.reason.contains("active task worktree")));
            assert!(repo.path().join("target/debug/app").exists());
            assert_eq!(
                crate::worktree::read_record_for_test("fixture-live").state,
                crate::worktree::TaskWorktreeState::Active
            );
        });
    }

    #[test]
    fn unreadable_task_worktree_registry_retains_cargo_targets() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("target/release/homeboy"), "artifact");
            let store = crate::paths::observation_db()
                .expect("observation database path")
                .parent()
                .expect("observation data root")
                .join("task-worktrees");
            fs::create_dir_all(&store).expect("create task worktree registry");
            fs::write(store.join("corrupt.json"), "{").expect("write corrupt registry record");

            let preview = cleanup_artifacts(ArtifactCleanupOptions {
                apply: false,
                ..dry_run_options(repo.path())
            })
            .expect("preview with unreadable registry");

            assert!(repo.path().join("target/release/homeboy").exists());
            assert!(preview.skipped.iter().any(|row| {
                row.relative_path == "target" && row.reason.contains("registry could not be read")
            }));
            assert_eq!(preview.worktrees[0].liveness, LIVENESS_UNKNOWN);
            assert_eq!(preview.registry_quarantines.len(), 1);
            assert!(preview.registry_quarantines[0].planned);
            assert!(std::path::Path::new(&preview.registry_quarantines[0].record_path).exists());
            assert!(
                !std::path::Path::new(&preview.registry_quarantines[0].quarantine_path).exists()
            );

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply with unreadable registry");
            assert_eq!(output.registry_quarantines.len(), 1);
            let quarantine = &output.registry_quarantines[0];
            assert!(!quarantine.planned);
            assert!(!std::path::Path::new(&quarantine.record_path).exists());
            assert!(std::path::Path::new(&quarantine.quarantine_path).exists());
            assert!(std::path::Path::new(&quarantine.provenance_path).exists());

            let persistent = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("cleanup retains unresolved quarantine");
            assert!(persistent.applied.is_empty());
            assert_eq!(persistent.registry_quarantines.len(), 1);
            assert!(repo.path().join("target").exists());

            let run_id = output
                .cleanup_run_ref
                .as_deref()
                .expect("apply cleanup run reference")
                .strip_prefix("homeboy://run/")
                .expect("run reference format");
            let run = crate::observation::ObservationStore::open_readonly()
                .expect("open cleanup provenance store")
                .get_run(run_id)
                .expect("read cleanup run")
                .expect("cleanup run exists");
            assert_eq!(
                run.metadata_json["cleanup"]["registry_quarantines"][0]["provenance_path"],
                quarantine.provenance_path
            );

            assert!(crate::worktree::clear_task_worktree_registry_quarantine(
                std::path::Path::new(&quarantine.provenance_path),
                false,
            )
            .is_err());
            crate::worktree::clear_task_worktree_registry_quarantine(
                std::path::Path::new(&quarantine.provenance_path),
                true,
            )
            .expect("verified terminal reconciliation");
            let repaired = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("cleanup after verified reconciliation");
            assert!(repaired.registry_quarantines.is_empty());
            assert!(repaired
                .applied
                .iter()
                .any(|row| row.relative_path == "target"));
            assert!(!repo.path().join("target").exists());
        });
    }

    #[test]
    fn unreadable_registry_retains_liveness_protected_extension_artifacts() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");
            let registry = crate::paths::observation_db()
                .expect("observation database path")
                .parent()
                .expect("observation data root")
                .join("task-worktrees");
            fs::create_dir_all(&registry).expect("create task worktree registry");
            fs::write(registry.join("corrupt.json"), "{").expect("write corrupt registry record");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("cleanup with unknown liveness");

            assert!(output.skipped.iter().any(|row| {
                row.relative_path == "deps" && row.reason.contains("liveness-protected")
            }));
            assert!(repo.path().join("deps/package/index.txt").exists());
        });
    }

    #[test]
    fn active_worktree_protection_can_be_opted_out_of() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");
            register_active_task_worktree(repo.path());

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                include_active_worktrees: true,
                max_scan_duration: None,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output.applied.iter().any(|row| row.relative_path == "deps"));
            assert!(!repo.path().join("deps").exists());
        });
    }

    #[test]
    fn opted_in_active_worktree_still_preserves_rust_target() {
        crate::test_support::with_isolated_home(|_| {
            let repo = repo_with_ignored_artifacts();
            let target = repo.path().join("target");
            write_file(&target.join("debug/app"), "artifact");
            register_active_task_worktree(repo.path());

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                path: Some(repo.path().to_path_buf()),
                apply: true,
                include_active_worktrees: true,
                ..Default::default()
            })
            .expect("apply cleanup");

            assert!(
                target.exists(),
                "an active worktree's Rust target must survive"
            );
            assert!(output.skipped.iter().any(|row| {
                row.relative_path == "target" && row.reason.contains("active task worktree")
            }));
        });
    }

    #[test]
    fn untracked_work_inside_a_declared_artifact_path_is_protected() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = TempDir::new().expect("repo tempdir");
            git(repo.path(), &["init", "-b", "main"]);
            write_file(&repo.path().join("src/lib.rs"), "source");
            write_file(&repo.path().join("scope.marker"), "{}");
            git(repo.path(), &["add", "src/lib.rs", "scope.marker"]);
            git(
                repo.path(),
                &[
                    "-c",
                    "user.name=Homeboy Test",
                    "-c",
                    "user.email=homeboy@example.test",
                    "commit",
                    "-m",
                    "initial",
                ],
            );
            // Nothing ignores this tree, so Git still considers its contents
            // unaccounted-for work rather than reconstructable output.
            write_file(&repo.path().join("deps/notes.txt"), "operator work");

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output
                .skipped
                .iter()
                .any(|row| row.relative_path == "deps" && row.reason.contains("untracked work")));
            assert!(repo.path().join("deps/notes.txt").exists());
        });
    }

    #[test]
    fn tracked_changes_inside_a_declared_artifact_path_are_protected() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/generated.txt"), "generated");
            git(repo.path(), &["add", "--force", "deps/generated.txt"]);

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output.skipped.iter().any(|row| row.relative_path == "deps"
                && row.reason.contains("tracked or staged source changes")));
            assert!(repo.path().join("deps/generated.txt").exists());
        });
    }

    #[test]
    fn committed_artifact_content_is_protected_even_when_clean() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = TempDir::new().expect("repo tempdir");
            git(repo.path(), &["init", "-b", "main"]);
            write_file(&repo.path().join("src/lib.rs"), "source");
            write_file(&repo.path().join("scope.marker"), "{}");
            // A repository that commits its generated tree on purpose. The
            // working tree is clean, so no status entry reports it.
            write_file(&repo.path().join("deps/index.txt"), "committed output");
            commit_all(repo.path());

            let output = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("apply");

            assert!(output.candidates.is_empty());
            assert!(output
                .skipped
                .iter()
                .any(|row| row.relative_path == "deps" && row.reason.contains("tracked by Git")));
            assert!(repo.path().join("deps/index.txt").exists());
        });
    }

    #[test]
    fn applying_extension_declared_cleanup_twice_is_idempotent() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(&repo.path().join("deps/package/index.txt"), "installed");

            let first = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("first apply");
            let second = cleanup_artifacts(ArtifactCleanupOptions {
                apply: true,
                ..dry_run_options(repo.path())
            })
            .expect("second apply");

            assert_eq!(first.applied_count, 1);
            assert!(first.reclaimed_allocated_bytes > 0);
            assert_eq!(second.candidate_count, 0);
            assert_eq!(second.applied_count, 0);
            assert_eq!(second.failure_count, 0);
            assert_eq!(second.reclaimed_bytes, 0);
            assert!(!repo.path().join("deps").exists());
            assert!(repo.path().join("src/lib.rs").exists());
        });
    }

    #[test]
    fn repository_declarations_win_over_ecosystem_declarations() {
        crate::test_support::with_isolated_home(|_| {
            install_artifact_cleanup_extension("fixture", dependency_tree_declaration(false));
            let repo = repo_with_ignored_artifacts();
            write_file(
                &repo.path().join("homeboy.json"),
                r#"{"artifact_cleanup_paths":["deps"]}"#,
            );
            write_file(&repo.path().join("deps/package/index.txt"), "installed");

            let declarations = artifact_declarations(repo.path()).expect("declarations");

            let deps: Vec<_> = declarations
                .iter()
                .filter(|row| row.relative_path == "deps")
                .collect();
            assert_eq!(deps.len(), 1, "one path resolves to one declaration");
            assert_eq!(deps[0].declared_by, "homeboy.json:artifact_cleanup_paths");
            assert!(!deps[0].liveness_protected);
        });
    }
}
