use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use crate::component::{self, TargetSpec};
use crate::error::{Error, Result};
use crate::ownership;
use crate::{git, paths};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod convergence;
pub mod cook_baselines;
mod queue_ops;
mod reaping;
mod reclaim;
pub mod stale_destination;
mod store_ops;
mod types;
mod unrecorded;

static TASK_WORKTREE_REGISTRY_GATE: OnceLock<RwLock<()>> = OnceLock::new();
const MALFORMED_RECORD_REPAIR_LIMIT: usize = 20;

pub use crate::workspace_claim::WorkspaceIdentity;
pub use reaping::{
    read_task_worktree_reaping_audit_in_root, TASK_WORKTREE_REAPING_AUDIT_NAMESPACE,
    TASK_WORKTREE_REAPING_AUDIT_SCHEMA,
};
pub use store_ops::branch_checked_out_elsewhere;
pub use store_ops::inventory_apply_would_reconcile;
pub use types::{
    authority_set_fingerprint, task_worktree_workspace_identity, AdoptedWorkspaceInventoryRecord,
    AdoptedWorkspaceRecord, BranchCleanupIntent, BranchCleanupStatus, CleanupPolicy,
    MissingActiveWorktree, MissingActiveWorktreeReason, TaskWorktreeReapingAudit,
    TaskWorktreeRecord, TaskWorktreeState, TerminalWorkspaceAuthorityObservation,
    TerminalWorkspaceAuthorityProof, WorkspaceRefRecord, WorktreeAdoptOptions, WorktreeAdoptOutput,
    WorktreeAdoptedInventoryPage, WorktreeAuthorityRefusal, WorktreeBranchCleanupReport,
    WorktreeCleanupCandidate, WorktreeCleanupCounts, WorktreeCleanupOptions, WorktreeCleanupOutput,
    WorktreeCleanupPageOptions, WorktreeCleanupSkipped, WorktreeCreateAction,
    WorktreeCreateEvidence, WorktreeCreateOptions, WorktreeCreateOutput,
    WorktreeCreateReconciliation, WorktreeHandoffFreshness, WorktreeHandoffFreshnessProof,
    WorktreeImportOptions, WorktreeImportOutput, WorktreeInventoryAuthorization,
    WorktreeInventoryCrossTab, WorktreeInventoryLocalEvidence, WorktreeInventoryOptions,
    WorktreeInventoryOutput, WorktreeInventoryRecord, WorktreeLeaseActivity,
    WorktreeListDiagnostic, WorktreeListOptions, WorktreeListOutput, WorktreeLivenessAuthority,
    WorktreeOrphanAction, WorktreeOrphanDisposition, WorktreeOwnershipProbe,
    WorktreeQueueCreateFailure, WorktreeQueueCreateOptions, WorktreeQueueCreateOutput,
    WorktreeQueueCreateRequest, WorktreeQueueCreateRow, WorktreeQueueCreateStatus,
    WorktreeQueueLockHolder, WorktreeReclaimCandidate, WorktreeReclaimCounts,
    WorktreeReclaimOptions, WorktreeReclaimOutput, WorktreeReclaimRemoved, WorktreeReclaimSkipped,
    WorktreeReclaimedClaimant, WorktreeReconciliationAction, WorktreeReconciliationAuthority,
    WorktreeReconciliationResult, WorktreeRemoveOptions, WorktreeRemoveOutput,
    WorktreeSafetyReport, WorktreeStaleLeaseRelease, WorktreeStatusOutput,
    TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY, TERMINAL_WORKSPACE_AUTHORITY_SCHEMA,
};
pub use unrecorded::{remove_linked_checkout, UNRECORDED_WORKTREE_LIVENESS};

/// The managed handle a repo and branch pair resolves to. Creation slugifies the
/// branch, so `fix/1234-x` becomes `repo@fix-1234-x` and the handle a caller must
/// pass is not the branch it typed. Callers that report a missing destination use
/// this to name the handle they actually looked for instead of leaving the reader
/// to guess the slug rule.
pub use queue_ops::worktree_handle as handle_for_branch;

/// Resolve the same source checkout native worktree creation uses, without creating it.
pub fn create_source_checkout(component_id: &str) -> Result<PathBuf> {
    source_checkout_for_worktree(&resolve_create_target(component_id, None)?)
}

pub fn create(options: WorktreeCreateOptions) -> Result<WorktreeCreateOutput> {
    create_with_store(options, &metadata_dir()?)
}

pub(crate) fn create_with_start(
    options: WorktreeCreateOptions,
    pinned_start: Option<&str>,
) -> Result<WorktreeCreateOutput> {
    store_ops::create_at_with_store(options, &metadata_dir()?, None, pinned_start)
}

/// Create a managed linked worktree at an explicit destination using the native lifecycle.
pub fn create_at(
    options: WorktreeCreateOptions,
    destination: &Path,
) -> Result<WorktreeCreateOutput> {
    store_ops::create_at_with_store(options, &metadata_dir()?, Some(destination), None)
}

pub fn adopt(options: WorktreeAdoptOptions) -> Result<WorktreeAdoptOutput> {
    adopt_with_store(options, &adopted_metadata_dir()?)
}

pub fn import(options: WorktreeImportOptions) -> Result<WorktreeImportOutput> {
    import_with_store(options, &metadata_dir()?)
}

pub fn list() -> Result<WorktreeListOutput> {
    with_task_worktree_registry_read_lock(list_unlocked)
}

/// Run ids that own an active task-worktree record below `data_root`.
///
/// An owning run's lifecycle record is the terminal authority its worktree is
/// reconciled against, so run retention keeps these runs until their worktrees
/// are resolved (#15844). Unreadable manifests are quarantined by registry
/// repair and never reconciled, so they hold no run.
pub fn run_ids_owning_active_worktrees_in_root(
    data_root: &Path,
) -> Result<std::collections::HashSet<String>> {
    with_task_worktree_registry_read_lock_in_root(data_root, || {
        let (records, _) = store_ops::scan_registry(&metadata_dir_in_root(data_root))?;
        Ok(records
            .into_iter()
            .filter(|record| record.state == TaskWorktreeState::Active)
            .filter_map(|record| record.run_id)
            .collect())
    })
}

/// Verify that a path is Git's registered linked-worktree root, rather than a
/// primary checkout or a directory containing an untrusted `.git` file.
pub use store_ops::verify_linked_worktree_root;

/// Whether `root` is an active native task worktree recorded for this source.
/// Read the atomically published records without taking the registry lock:
/// component resolution also runs while task worktree creation holds it.
pub(crate) fn is_registered_task_checkout(root: &Path, source: &Path) -> Result<bool> {
    let (records, _) = store_ops::scan_registry(&metadata_dir()?)?;
    Ok(records.into_iter().any(|record| {
        record.state.holds_checkout()
            && Path::new(&record.worktree_path)
                .canonicalize()
                .as_deref()
                .ok()
                == Some(root)
            && Path::new(&record.source_checkout)
                .canonicalize()
                .as_deref()
                .ok()
                == Some(source)
    }) && verify_linked_worktree_root(root).is_ok())
}

/// Retire residue records from the native task-worktree registry.
///
/// A tombstone whose path is gone and that no live process claims is residue.
/// Retirement does not consult free-space reserve gates.
pub fn retire_residue() -> Result<Vec<String>> {
    retire_residue_with_store(&metadata_dir()?)
}

pub(crate) fn retire_residue_in_root(data_root: &Path) -> Result<Vec<String>> {
    let store = metadata_dir_in_root(data_root);
    with_task_worktree_registry_write_lock_at(&store, || retire_residue_unlocked(&store))
}

/// Read a bounded, stable keyset page for the operator-facing worktree list.
pub fn list_page(options: WorktreeListOptions) -> Result<WorktreeListOutput> {
    with_task_worktree_registry_read_lock(|| list_page_with_store(&metadata_dir()?, options))
}

/// Report the live write holder for a checkout path, including component
/// subdirectories. Unmanaged paths return `None` rather than failing closed.
pub fn ownership_probe(path: &Path) -> Result<Option<WorktreeOwnershipProbe>> {
    let data_root = paths::homeboy_data()?;
    ownership_probe_in_root(path, &data_root, now_ms())
}

/// Refuse a write when a different live owner holds the managed checkout.
/// `force` is an explicit operator override, not an authority receipt.
pub fn enforce_write_ownership(
    path: &Path,
    caller_owner_id: Option<&str>,
    force: bool,
) -> Result<Option<WorktreeOwnershipProbe>> {
    let probe = ownership_probe(path)?;
    if force {
        return Ok(probe);
    }
    let Some(status) = probe.as_ref() else {
        return Ok(None);
    };
    let foreign = status
        .live_holders
        .iter()
        .filter(|holder| Some(holder.as_str()) != caller_owner_id)
        .cloned()
        .collect::<Vec<_>>();
    if !foreign.is_empty() {
        return Err(Error::validation_invalid_argument(
            "worktree_write_ownership",
            format!(
                "refusing to write managed worktree {}: held by live session(s) {}; pass --force to override",
                status.handle,
                foreign.join(", ")
            ),
            Some(status.path.clone()),
            Some(vec!["override: --force".to_string()]),
        ));
    }
    Ok(probe)
}

fn ownership_probe_in_root(
    path: &Path,
    data_root: &Path,
    now_ms: u64,
) -> Result<Option<WorktreeOwnershipProbe>> {
    let requested = normalize_existing_path(path);
    let record = list_with_store(&metadata_dir_in_root(data_root))?
        .worktrees
        .into_iter()
        .filter(|record| {
            let root = normalize_existing_path(Path::new(&record.worktree_path));
            requested == root || requested.starts_with(&root)
        })
        .max_by_key(|record| Path::new(&record.worktree_path).components().count());
    let Some(record) = record else {
        return Ok(None);
    };
    let workspace = record.effective_workspace_identity()?;
    let owners = crate::workspace_claim::WorkspaceClaimStore::in_data_root(data_root)
        .owner_status(&workspace, now_ms)?;
    let live_holders = owners
        .iter()
        .map(|owner| owner.owner_id.clone())
        .collect::<Vec<_>>();
    let live_holder = record
        .run_id
        .as_ref()
        .filter(|run_id| live_holders.contains(run_id))
        .cloned()
        .or_else(|| live_holders.first().cloned());
    let holder = live_holder.or_else(|| record.run_id.clone());
    let stopped =
        record.state != TaskWorktreeState::Active || record.terminal_disposition.is_some();
    let activity = if stopped {
        WorktreeLeaseActivity::Stopped
    } else if live_holders.is_empty() {
        WorktreeLeaseActivity::Stale
    } else {
        WorktreeLeaseActivity::Live
    };
    let lease_expires_at_ms = holder.as_ref().and_then(|holder| {
        owners
            .iter()
            .find(|owner| &owner.owner_id == holder)
            .map(|owner| owner.expires_at_ms)
    });
    Ok(Some(WorktreeOwnershipProbe {
        handle: record.id,
        path: record.worktree_path,
        holder,
        lifecycle_state: record
            .terminal_disposition
            .unwrap_or_else(|| match record.state {
                TaskWorktreeState::Active => "active".to_string(),
                TaskWorktreeState::Terminal => "terminal".to_string(),
                TaskWorktreeState::Removed => "removed".to_string(),
            }),
        heartbeat_fresh: !owners.is_empty(),
        activity,
        lease_expires_at_ms,
        live_holders,
    }))
}

fn normalize_existing_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

use homeboy_engine_primitives::now_ms;

pub(crate) fn list_workspace_refs() -> Result<Vec<WorkspaceRefRecord>> {
    let mut records = list()?
        .worktrees
        .into_iter()
        .map(WorkspaceRefRecord::Task)
        .collect::<Vec<_>>();
    records.extend(
        list_adopted_with_store(&adopted_metadata_dir()?)?
            .into_iter()
            .map(WorkspaceRefRecord::Adopted),
    );
    records.sort_by(|left, right| left.handle().cmp(right.handle()));
    Ok(records)
}

pub fn inventory(
    options: WorktreeInventoryOptions,
    authority: &dyn WorktreeReconciliationAuthority,
) -> Result<WorktreeInventoryOutput> {
    inventory_with_store_and_authority(
        options,
        &metadata_dir()?,
        &adopted_metadata_dir()?,
        authority,
    )
}

/// Cache exact terminal authority evidence before a reconciliation claim is
/// acquired. The record revision is intentionally unchanged: the receipt binds
/// the revision that was observed and is checked again under the claim/registry
/// lease before mutation.
pub fn persist_terminal_workspace_authority(
    id: &str,
    expected_revision: u64,
    proof: TerminalWorkspaceAuthorityProof,
) -> Result<()> {
    with_task_worktree_registry_write_lock(|| {
        let store = metadata_dir()?;
        let mut record = read_record(&store, id)?;
        if record.lifecycle_revision != expected_revision
            || !proof.exact_for(&record, record.run_id.as_deref())
        {
            return Err(Error::validation_invalid_argument(
                "terminal_workspace_authority",
                "terminal workspace authority proof does not exactly bind the current manifest",
                Some(id.to_string()),
                None,
            ));
        }
        match &record.terminal_workspace_authority {
            Some(existing) if existing != &proof => Err(Error::validation_invalid_argument(
                "terminal_workspace_authority",
                "terminal workspace authority proof conflicts with immutable manifest evidence",
                Some(id.to_string()),
                None,
            )),
            Some(_) => Ok(()),
            None => {
                record.terminal_workspace_authority = Some(proof);
                store_ops::write_record_unlocked(&store, &record)
            }
        }
    })
}

/// Bind one terminal outcome to the native lifecycle owner. Cleanup remains a
/// separate authority-gated operation; finalization only makes successful runs
/// eligible and durably preserves every non-successful workspace.
pub fn finalize_provider_lifecycle(
    id: &str,
    owner_run_ref: &str,
    disposition: crate::worktree_provider::WorktreeTerminalDisposition,
) -> Result<TaskWorktreeRecord> {
    finalize_provider_lifecycle_with_effect_fence(id, owner_run_ref, disposition, || Ok(()))
}

pub fn finalize_provider_lifecycle_with_effect_fence(
    id: &str,
    owner_run_ref: &str,
    disposition: crate::worktree_provider::WorktreeTerminalDisposition,
    before_effect: impl FnOnce() -> Result<()>,
) -> Result<TaskWorktreeRecord> {
    with_task_worktree_registry_write_lock(|| {
        let store = metadata_dir()?;
        let mut record = read_record(&store, id)?;
        if record.run_id.as_deref() != Some(owner_run_ref) {
            return Err(Error::validation_invalid_argument(
                "owner_run_ref",
                "native worktree lifecycle owner does not match the finalization request",
                Some(owner_run_ref.to_string()),
                None,
            ));
        }
        if let Some(existing) = record.terminal_disposition.as_deref() {
            if existing != disposition.as_str() {
                return Err(Error::validation_invalid_argument(
                    "terminal_disposition",
                    "native worktree lifecycle already finalized with a different disposition",
                    Some(existing.to_string()),
                    None,
                ));
            }
            return Ok(record);
        }
        record.cleanup_policy =
            if disposition == crate::worktree_provider::WorktreeTerminalDisposition::Succeeded {
                CleanupPolicy::RemoveWhenSafe
            } else {
                CleanupPolicy::PreserveOnFailure
            };
        record.terminal_disposition = Some(disposition.as_str().to_string());
        record.lifecycle_revision = record.lifecycle_revision.checked_add(1).ok_or_else(|| {
            Error::validation_invalid_argument(
                "lifecycle_revision",
                "task worktree lifecycle revision overflowed during finalization",
                Some(id.to_string()),
                None,
            )
        })?;
        record.terminal_workspace_authority = None;
        // The disposition is recorded; leave `active` now unless a live run,
        // lease or claim still owns the workspace. Cleanup settles the rest.
        store_ops::settle_terminal_record(
            &mut record,
            &store_ops::workspace_claim_store_for_worktrees(&store)?,
        );
        before_effect()?;
        store_ops::write_record_unlocked(&store, &record)?;
        Ok(record)
    })
}

pub(crate) fn list_unlocked() -> Result<WorktreeListOutput> {
    list_with_store(&metadata_dir()?)
}

pub(crate) fn list_unlocked_in_root(data_root: &Path) -> Result<WorktreeListOutput> {
    list_with_store(&metadata_dir_in_root(data_root))
}

/// Checkout paths of registry-active task worktrees.
pub(crate) fn registry_active_paths_unlocked() -> Result<Vec<String>> {
    store_ops::registry_active_paths(&metadata_dir()?)
}

/// Move every finished, unowned task-worktree record out of `active`.
pub(crate) fn settle_terminal_task_worktrees() -> Result<Vec<String>> {
    let store = metadata_dir()?;
    with_task_worktree_registry_write_lock_at(&store, || {
        store_ops::settle_terminal_records_unlocked(&store)
    })
}

/// Checkout paths of registry-active task worktrees under `data_root`.
pub(crate) fn registry_active_paths_unlocked_in_root(data_root: &Path) -> Result<Vec<String>> {
    store_ops::registry_active_paths(&metadata_dir_in_root(data_root))
}

/// Move every finished, unowned task-worktree record under `data_root` out of
/// `active`, returning the settled handles.
pub(crate) fn settle_terminal_task_worktrees_in_root(data_root: &Path) -> Result<Vec<String>> {
    let store = metadata_dir_in_root(data_root);
    with_task_worktree_registry_write_lock_at(&store, || {
        store_ops::settle_terminal_records_unlocked(&store)
    })
}

/// Evidence retained when a malformed task-worktree record is removed from the
/// active registry. The original bytes and this provenance sidecar remain under
/// `.quarantine`, so uncertain activity is never silently discarded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskWorktreeRegistryQuarantine {
    pub record_path: String,
    pub quarantine_path: String,
    pub provenance_path: String,
    pub reason: String,
    #[serde(default)]
    pub planned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_at: Option<String>,
    pub quarantined_at: String,
}

/// Plan or apply bounded malformed-record quarantine. Every returned record
/// remains active protection until `clear_task_worktree_registry_quarantine`
/// records an explicit verified terminal reconciliation.
///
/// Binaries of different versions share one registry (a runner daemon, the
/// CLI and long-running Cooks are upgraded at different moments). A record
/// that is a well-formed JSON object this binary cannot type was written by
/// another schema, not corrupted: it stays in place. Applying also restores
/// any quarantined record that reads cleanly now and whose handle is free, so
/// records an older binary moved aside come back once a binary that
/// understands them runs repair.
pub(crate) fn reconcile_malformed_task_worktree_records(
    apply: bool,
) -> Result<Vec<TaskWorktreeRegistryQuarantine>> {
    reconcile_malformed_task_worktree_records_with_store(apply, &metadata_dir()?)
}

pub(crate) fn reconcile_malformed_task_worktree_records_in_root(
    apply: bool,
    data_root: &Path,
) -> Result<Vec<TaskWorktreeRegistryQuarantine>> {
    reconcile_malformed_task_worktree_records_with_store(apply, &metadata_dir_in_root(data_root))
}

fn reconcile_malformed_task_worktree_records_with_store(
    apply: bool,
    store: &Path,
) -> Result<Vec<TaskWorktreeRegistryQuarantine>> {
    with_task_worktree_registry_write_lock_at(store, || {
        if !store.exists() {
            return Ok(Vec::new());
        }
        let quarantine = store.join(".quarantine");
        if apply {
            restore_readable_quarantines(store, &quarantine)?;
        }
        let mut entries: Vec<_> = fs::read_dir(&store)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(store.display().to_string()))
            })?
            .collect::<std::result::Result<_, _>>()
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(store.display().to_string()))
            })?;
        entries.sort_by_key(|entry| entry.file_name());

        let mut quarantined = active_task_worktree_registry_quarantines(&quarantine)?;
        let mut repaired_count = 0;
        for entry in entries {
            if repaired_count == MALFORMED_RECORD_REPAIR_LIMIT
                || entry
                    .path()
                    .extension()
                    .and_then(|extension| extension.to_str())
                    != Some("json")
            {
                continue;
            }
            let path = entry.path();
            let Err(error) = read_record_path(&path) else {
                continue;
            };
            if written_by_another_schema(&path) {
                continue;
            }
            let quarantined_at = chrono::Utc::now().to_rfc3339();
            let name = entry.file_name().to_string_lossy().to_string();
            let quarantined_path = quarantine.join(format!("{name}-{}.json", uuid::Uuid::new_v4()));
            let provenance_path = quarantined_path.with_extension("provenance.json");
            let mut record = TaskWorktreeRegistryQuarantine {
                record_path: path.display().to_string(),
                quarantine_path: quarantined_path.display().to_string(),
                provenance_path: provenance_path.display().to_string(),
                reason: error.message,
                planned: !apply,
                cleared_at: None,
                quarantined_at,
            };
            if !apply {
                quarantined.push(record);
                repaired_count += 1;
                continue;
            }
            fs::create_dir_all(&quarantine).map_err(|error| {
                Error::internal_io(error.to_string(), Some(quarantine.display().to_string()))
            })?;
            record.planned = false;
            let provenance = serde_json::to_string_pretty(&record).map_err(|error| {
                Error::internal_json(error.to_string(), Some(record.provenance_path.clone()))
            })?;
            crate::io::write_output_file_atomically(
                &provenance_path,
                format!("{provenance}\n"),
                crate::io::OutputWriteOptions::file(),
            )
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(record.provenance_path.clone()))
            })?;
            if let Err(error) = fs::rename(&path, &quarantined_path) {
                let _ = fs::remove_file(&provenance_path);
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(path.display().to_string()),
                ));
            }
            quarantined.push(record);
            repaired_count += 1;
        }
        Ok(quarantined)
    })
}

/// Whether an unreadable record is a well-formed JSON object this binary cannot
/// type: another Homeboy schema's record, not corruption.
fn written_by_another_schema(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&raw).is_ok_and(|value| value.is_object())
        && serde_json::from_str::<TaskWorktreeRecord>(&raw).is_err()
}

/// Return quarantined records that read cleanly now to their handle, unless
/// that handle has since been reused. The quarantined bytes and provenance stay
/// as evidence; the provenance is marked cleared so it no longer counts as an
/// active quarantine.
fn restore_readable_quarantines(store: &Path, quarantine: &Path) -> Result<()> {
    for mut record in active_task_worktree_registry_quarantines(quarantine)? {
        let record_path = Path::new(&record.record_path);
        let quarantined = Path::new(&record.quarantine_path);
        if record_path.parent() != Some(store)
            || record_path.exists()
            || read_record_path(quarantined).is_err()
        {
            continue;
        }
        let raw = fs::read_to_string(quarantined).map_err(|error| {
            Error::internal_io(error.to_string(), Some(record.quarantine_path.clone()))
        })?;
        crate::io::write_output_file_atomically(
            record_path,
            raw,
            crate::io::OutputWriteOptions::file(),
        )
        .map_err(|error| Error::internal_io(error.to_string(), Some(record.record_path.clone())))?;
        record.cleared_at = Some(chrono::Utc::now().to_rfc3339());
        let provenance = serde_json::to_string_pretty(&record).map_err(|error| {
            Error::internal_json(error.to_string(), Some(record.provenance_path.clone()))
        })?;
        crate::io::write_output_file_atomically(
            Path::new(&record.provenance_path),
            format!("{provenance}\n"),
            crate::io::OutputWriteOptions::file(),
        )
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some(record.provenance_path.clone()))
        })?;
    }
    Ok(())
}

/// Mark one retained quarantine as terminally reconciled without deleting its
/// original bytes. The caller supplies the explicit verified-terminal decision.
pub fn clear_task_worktree_registry_quarantine(
    provenance_path: &Path,
    verified_terminal: bool,
) -> Result<TaskWorktreeRegistryQuarantine> {
    if !verified_terminal {
        return Err(Error::validation_invalid_argument(
            "verified_terminal",
            "clearing quarantined worktree evidence requires verified terminal reconciliation",
            Some(provenance_path.display().to_string()),
            None,
        ));
    }
    with_task_worktree_registry_write_lock(|| {
        let quarantine = metadata_dir()?.join(".quarantine");
        if !provenance_path.starts_with(&quarantine) {
            return Err(Error::validation_invalid_argument(
                "provenance_path",
                "quarantine provenance path is outside the task-worktree registry",
                Some(provenance_path.display().to_string()),
                None,
            ));
        }
        let raw = fs::read_to_string(provenance_path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(provenance_path.display().to_string()),
            )
        })?;
        let mut record: TaskWorktreeRegistryQuarantine =
            serde_json::from_str(&raw).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some(provenance_path.display().to_string()),
                )
            })?;
        if !Path::new(&record.quarantine_path).exists() {
            return Err(Error::validation_invalid_argument(
                "provenance_path",
                "quarantined worktree evidence is missing",
                Some(record.quarantine_path.clone()),
                None,
            ));
        }
        record.planned = false;
        record.cleared_at = Some(chrono::Utc::now().to_rfc3339());
        let raw = serde_json::to_string_pretty(&record).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some(provenance_path.display().to_string()),
            )
        })?;
        crate::io::write_output_file_atomically(
            provenance_path,
            format!("{raw}\n"),
            crate::io::OutputWriteOptions::file(),
        )
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(provenance_path.display().to_string()),
            )
        })?;
        Ok(record)
    })
}

pub fn list_task_worktree_registry_quarantines() -> Result<Vec<TaskWorktreeRegistryQuarantine>> {
    with_task_worktree_registry_read_lock(|| {
        active_task_worktree_registry_quarantines(&metadata_dir()?.join(".quarantine"))
    })
}

fn active_task_worktree_registry_quarantines(
    quarantine: &Path,
) -> Result<Vec<TaskWorktreeRegistryQuarantine>> {
    if !quarantine.exists() {
        return Ok(Vec::new());
    }
    let mut quarantines = Vec::new();
    for entry in fs::read_dir(quarantine).map_err(|error| {
        Error::internal_io(error.to_string(), Some(quarantine.display().to_string()))
    })? {
        let path = entry
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(quarantine.display().to_string()))
            })?
            .path();
        if !path.to_string_lossy().ends_with(".provenance.json") {
            continue;
        }
        let raw = fs::read_to_string(&path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        let record: TaskWorktreeRegistryQuarantine =
            serde_json::from_str(&raw).map_err(|error| {
                Error::internal_json(error.to_string(), Some(path.display().to_string()))
            })?;
        if record.cleared_at.is_none() {
            quarantines.push(record);
        }
    }
    quarantines.sort_by(|left, right| left.provenance_path.cmp(&right.provenance_path));
    Ok(quarantines)
}

/// Hold a shared lease over the task-worktree registry while a caller reads
/// liveness and mutates a worktree-local resource. Registry writers take the
/// matching exclusive lease before atomically publishing their next snapshot.
pub(crate) fn with_task_worktree_registry_read_lock<T>(
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_task_worktree_registry_read_lock_at(&metadata_dir()?, operation)
}

pub(crate) fn with_task_worktree_registry_read_lock_in_root<T>(
    data_root: &Path,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_task_worktree_registry_read_lock_at(&metadata_dir_in_root(data_root), operation)
}

fn with_task_worktree_registry_read_lock_at<T>(
    store: &Path,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _gate = TASK_WORKTREE_REGISTRY_GATE
        .get_or_init(|| RwLock::new(()))
        .read()
        .map_err(|_| Error::internal_unexpected("task worktree registry read gate poisoned"))?;
    let _lock = match open_existing_task_worktree_registry_lock(store)? {
        Some(lock) => {
            lock.lock_shared().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("lock task worktree registry for read".to_string()),
                )
            })?;
            Some(lock)
        }
        None => None,
    };
    operation()
}

pub(super) fn with_task_worktree_registry_write_lock<T>(
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_task_worktree_registry_write_lock_at(&metadata_dir()?, operation)
}

fn with_task_worktree_registry_write_lock_at<T>(
    store: &Path,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _gate = TASK_WORKTREE_REGISTRY_GATE
        .get_or_init(|| RwLock::new(()))
        .write()
        .map_err(|_| Error::internal_unexpected("task worktree registry write gate poisoned"))?;
    let lock = open_task_worktree_registry_lock_at(store)?;
    lock.lock_exclusive().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("lock task worktree registry for write".to_string()),
        )
    })?;
    operation()
}

pub(super) fn with_task_worktree_registry_write_lock_until<T>(
    deadline: std::time::Instant,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(Error::internal_io(
                "task-worktree registry lease deadline exhausted",
                Some("lock task worktree registry".into()),
            ));
        }
        if let Ok(gate) = TASK_WORKTREE_REGISTRY_GATE
            .get_or_init(|| RwLock::new(()))
            .try_write()
        {
            if std::time::Instant::now() >= deadline {
                return Err(Error::internal_io(
                    "task-worktree registry lease deadline exhausted",
                    Some("lock task worktree registry".into()),
                ));
            }
            let lock = open_task_worktree_registry_lock_at(&metadata_dir()?)?;
            while lock.try_lock_exclusive().is_err() {
                if std::time::Instant::now() >= deadline {
                    return Err(Error::internal_io(
                        "task-worktree registry lease deadline exhausted",
                        Some("lock task worktree registry".into()),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if std::time::Instant::now() >= deadline {
                return Err(Error::internal_io(
                    "task-worktree registry lease deadline exhausted",
                    Some("lock task worktree registry".into()),
                ));
            }
            let result = operation();
            drop(gate);
            return result;
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::internal_io(
                "task-worktree registry lease deadline exhausted",
                Some("lock task worktree registry".into()),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn open_task_worktree_registry_lock_at(store: &Path) -> Result<std::fs::File> {
    let parent = store.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "task worktree store has no parent: {}",
            store.display()
        ))
    })?;
    crate::engine::local_files::create_dir_all_durably(parent)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join("task-worktrees.lock"))
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("open task worktree registry lock".to_string()),
            )
        })
}

fn open_existing_task_worktree_registry_lock(store: &Path) -> Result<Option<std::fs::File>> {
    let parent = store.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "task worktree store has no parent: {}",
            store.display()
        ))
    })?;
    match OpenOptions::new()
        .read(true)
        .open(parent.join("task-worktrees.lock"))
    {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some("open task worktree registry lock for read".to_string()),
        )),
    }
}

pub fn status(id: &str) -> Result<WorktreeStatusOutput> {
    status_with_store(id, &metadata_dir()?)
}

pub fn resolve(id: &str) -> Result<TaskWorktreeRecord> {
    read_record(&metadata_dir()?, id)
}

/// Returns `None` only when no Homeboy task-worktree record exists. Callers
/// that support an external provider can use this to avoid masking corrupt
/// Homeboy records with a provider fallback.
pub fn resolve_if_present(id: &str) -> Result<Option<TaskWorktreeRecord>> {
    let path = record_path(&metadata_dir()?, id);
    if !path.exists() {
        return Ok(None);
    }
    read_record_path(&path).map(Some)
}

pub fn resolve_workspace_ref(handle: &str) -> Result<WorkspaceRefRecord> {
    resolve_workspace_ref_if_present(handle)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "workspace_ref",
            "Workspace handle does not match a Homeboy task worktree or adopted workspace",
            Some(handle.to_string()),
            None,
        )
    })
}

/// Returns `None` only when neither Homeboy workspace registry contains the
/// handle. Corrupt records remain errors so callers never mask them with an
/// external provider fallback.
pub fn resolve_workspace_ref_if_present(handle: &str) -> Result<Option<WorkspaceRefRecord>> {
    resolve_workspace_ref_if_present_in_root(handle, &paths::homeboy_data()?)
}

/// Resolve a workspace only within the owning lifecycle's registries.
pub fn resolve_workspace_ref_if_present_in_root(
    handle: &str,
    data_root: &Path,
) -> Result<Option<WorkspaceRefRecord>> {
    let task_path = record_path(&metadata_dir_in_root(data_root), handle);
    if task_path.exists() {
        return read_record_path(&task_path)
            .map(WorkspaceRefRecord::Task)
            .map(Some);
    }

    let adopted_path = record_path(&adopted_metadata_dir_in_root(data_root), handle);
    if adopted_path.exists() {
        return read_adopted_record_path(&adopted_path)
            .map(WorkspaceRefRecord::Adopted)
            .map(Some);
    }

    Ok(None)
}

pub fn remove(options: WorktreeRemoveOptions) -> Result<WorktreeRemoveOutput> {
    remove_with_store(options, &metadata_dir()?)
}

/// Release a successfully finalized checkout without deleting its branch.
/// The exact finalized record must still be current when removal takes the lock.
pub fn remove_finalized(finalized: &TaskWorktreeRecord, reason: &str, reaper: &str) -> Result<()> {
    store_ops::remove_finalized(finalized, reason, reaper, &metadata_dir()?)
}

pub fn cleanup(options: WorktreeCleanupOptions) -> Result<WorktreeCleanupOutput> {
    cleanup_page(WorktreeCleanupPageOptions {
        cleanup: options,
        limit: usize::MAX,
        cursor: None,
        deadline: None,
    })
}

/// One bounded cleanup page: registry records first, then linked worktrees
/// discovered from each source checkout's `git worktree list`, so worktrees
/// with no Homeboy record are reclaimed by the same pass and cursor.
pub fn cleanup_page(options: WorktreeCleanupPageOptions) -> Result<WorktreeCleanupOutput> {
    let store = metadata_dir()?;
    let mut output = cleanup_with_store_page(options.clone(), &store)?;
    if output.next_cursor.is_none() {
        unrecorded::append_cleanup(&mut output, &options, &store)?;
    }
    Ok(output)
}

/// Reclaim disk space held by completed task-worktree loops.
///
/// The default is a non-mutating plan; only a `--apply` reclaim removes
/// workspaces, and the claim store refuses every removal that a live owner
/// lease still holds.
pub fn reclaim(options: WorktreeReclaimOptions) -> Result<WorktreeReclaimOutput> {
    reclaim_with_store(options, &metadata_dir()?)
}

/// Read the reaping audit trail under the current Homeboy data root.
pub fn read_task_worktree_reaping_audit() -> Result<Vec<TaskWorktreeReapingAudit>> {
    read_task_worktree_reaping_audit_in_root(&paths::homeboy_data()?)
}
pub use reaping::append_reaping_audit_in_root as publish_task_worktree_reaping_audit_in_root;

/// Register an active task-worktree record against the current test home.
///
/// Other modules gate behavior on task-worktree liveness and need a registered
/// active checkout to exercise it. Keeping the helper here means the record
/// store layout stays owned by this module instead of being reimplemented by
/// every caller's test fixtures.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn record_active_for_test(id: &str, worktree_path: &Path) {
    record_for_test(id, worktree_path, TaskWorktreeState::Active, None);
}

/// Register an active task worktree whose native lifecycle is owned by
/// `run_id`, as Cook provisioning records it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn record_active_for_run_at_for_test(id: &str, worktree_path: &Path, run_id: &str) {
    record_for_test(id, worktree_path, TaskWorktreeState::Active, Some(run_id));
}

/// Register an active task worktree linked from `source_checkout`, optionally
/// owned by `run_id`, as task-worktree provisioning records it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn record_linked_active_for_test(
    id: &str,
    source_checkout: &Path,
    worktree_path: &Path,
    run_id: Option<&str>,
) {
    write_test_record(
        id,
        source_checkout,
        worktree_path,
        TaskWorktreeState::Active,
        run_id,
    );
}

/// Register an active task worktree whose owner `run_id` already recorded
/// `disposition`, as a Cook finished before its record could leave `active`.
#[cfg(test)]
pub(crate) fn record_finalized_for_test(
    id: &str,
    worktree_path: &Path,
    run_id: &str,
    disposition: &str,
) {
    record_for_test(id, worktree_path, TaskWorktreeState::Active, Some(run_id));
    let store = metadata_dir().expect("task worktree store");
    let mut record = read_record(&store, id).expect("read task worktree record");
    record.terminal_disposition = Some(disposition.to_string());
    write_record(&store, &record).expect("write task worktree record");
}

/// Hold a live owner lease for `run_id` on the task worktree `id`.
#[cfg(test)]
pub(crate) fn register_live_owner_for_test(id: &str, run_id: &str) {
    let store = metadata_dir().expect("task worktree store");
    let record = read_record(&store, id).expect("read task worktree record");
    store_ops::workspace_claim_store_for_worktrees(&store)
        .expect("workspace claim store")
        .register_owner(
            record.effective_workspace_identity().expect("identity"),
            run_id,
            crate::workspace_claim::MAX_WORKSPACE_CLAIM_TTL_MS,
            now_ms(),
        )
        .expect("register live owner lease");
}

/// Read one task-worktree record from the current test home.
#[cfg(test)]
pub(crate) fn read_record_for_test(id: &str) -> TaskWorktreeRecord {
    read_record(&metadata_dir().expect("task worktree store"), id).expect("read record")
}

/// Register a retired (removed) task-worktree record against the current test home.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn record_removed_for_test(id: &str, worktree_path: &Path) {
    record_for_test(id, worktree_path, TaskWorktreeState::Removed, None);
}

#[cfg(test)]
pub(crate) fn record_for_run_for_test(id: &str, run_id: &str, state: TaskWorktreeState) {
    record_for_test(id, Path::new("/tmp/missing-fixture"), state, Some(run_id));
}

#[cfg(any(test, feature = "test-support"))]
fn record_for_test(id: &str, worktree_path: &Path, state: TaskWorktreeState, run_id: Option<&str>) {
    write_test_record(id, worktree_path, worktree_path, state, run_id);
}

#[cfg(any(test, feature = "test-support"))]
fn write_test_record(
    id: &str,
    source_checkout: &Path,
    worktree_path: &Path,
    state: TaskWorktreeState,
    run_id: Option<&str>,
) {
    let record = TaskWorktreeRecord {
        id: id.to_string(),
        component_id: "fixture".to_string(),
        source_checkout: source_checkout.to_string_lossy().to_string(),
        worktree_path: worktree_path.to_string_lossy().to_string(),
        branch: format!("task/{id}"),
        base_ref: "main".to_string(),
        task_url: None,
        run_id: run_id.map(str::to_string),
        cleanup_policy: CleanupPolicy::RemoveWhenSafe,
        terminal_disposition: None,
        branch_cleanup_intent: BranchCleanupIntent::default(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        state,
        workspace_identity: Some(
            WorkspaceIdentity::new("task-worktree", format!("fixture/{id}"))
                .expect("test workspace identity"),
        ),
        lifecycle_revision: 0,
        terminal_workspace_authority: None,
    };
    let store = metadata_dir().expect("task worktree store");
    write_record(&store, &record).expect("write task worktree record");
}

pub(crate) fn safety_report_for_provider(
    record: &TaskWorktreeRecord,
) -> Result<WorktreeSafetyReport> {
    safety_report(record)
}

pub(crate) fn resolve_active_task_for_provider_admission(id: &str) -> Result<TaskWorktreeRecord> {
    resolve_active_task_for_provider_admission_with_store(id, &metadata_dir()?)
}

#[cfg(test)]
pub(crate) fn remove_record_for_test(id: &str) {
    let store = metadata_dir().expect("task worktree store");
    fs::remove_file(record_path(&store, id)).expect("remove task worktree record");
}

use reclaim::*;
use store_ops::*;

pub fn queue_create(options: WorktreeQueueCreateOptions) -> Result<WorktreeQueueCreateOutput> {
    let mut rows = Vec::new();
    let total = options.requests.len();
    for (index, request) in options.requests.iter().enumerate() {
        let command = worktree_create_command(&options, request);
        let handle = worktree_handle(&options.repo, &request.branch);

        if options.dry_run {
            let planned = resolve_create_target(&options.repo, None).and_then(|target| {
                planned_create_path(
                    &target.component_id,
                    &source_checkout_for_worktree(&target)?,
                    &request.branch,
                    &options.from,
                )
            });
            match planned {
                Ok(path) => {
                    let mut row = queue_row(
                        &request.branch,
                        handle,
                        command,
                        WorktreeQueueCreateStatus::WouldCreate,
                    );
                    row.path = Some(path);
                    rows.push(row);
                }
                Err(error) => {
                    let mut row = queue_row(
                        &request.branch,
                        handle,
                        command,
                        WorktreeQueueCreateStatus::Failed,
                    );
                    row.failure = Some(queue_failure(&error));
                    row.error = Some(error.message);
                    rows.push(row);
                }
            }
            continue;
        }

        let created = if let Some(lifecycle) = &request.provider_lifecycle {
            let task_url = request.task_url.clone().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "task_url",
                    "managed queue worktree requires task_url",
                    Some(handle.clone()),
                    None,
                )
            })?;
            crate::worktree_provider::ensure_worktree_provision(
                &crate::worktree_provider::WorktreeProvisionIntent {
                    handle: handle.clone(),
                    repo: options.repo.clone(),
                    base: options.from.clone(),
                    head: request.branch.clone(),
                    task_url: Some(task_url),
                },
                lifecycle,
            )
            .map(|provision| provision.destination.ownership.path)
        } else {
            create(WorktreeCreateOptions {
                component_id: options.repo.clone(),
                branch: request.branch.clone(),
                from: Some(options.from.clone()),
                task_url: request.task_url.clone(),
                run_id: request.run_id.clone(),
                cleanup_policy: None,
                require_handoff_freshness: false,
                source_path: None,
            })
            .map(|created| created.record.worktree_path)
        };
        match created {
            Ok(path) => {
                let mut row = queue_row(
                    &request.branch,
                    handle,
                    command,
                    WorktreeQueueCreateStatus::Created,
                );
                row.path = Some(path);
                rows.push(row);
            }
            Err(error) => {
                let mut row = queue_row(
                    &request.branch,
                    handle,
                    command,
                    WorktreeQueueCreateStatus::Failed,
                );
                row.failure = Some(queue_failure(&error));
                row.error = Some(error.message);
                rows.push(row);
                for queued_request in options.requests.iter().take(total).skip(index + 1) {
                    rows.push(queue_row(
                        &queued_request.branch,
                        worktree_handle(&options.repo, &queued_request.branch),
                        worktree_create_command(&options, queued_request),
                        WorktreeQueueCreateStatus::Queued,
                    ));
                }
                break;
            }
        }
    }

    Ok(WorktreeQueueCreateOutput {
        schema: "homeboy/worktree-queue-create/v1",
        repo: options.repo,
        base_ref: options.from,
        dry_run: options.dry_run,
        rows,
    })
}

fn queue_failure(error: &Error) -> WorktreeQueueCreateFailure {
    let provider_id = error
        .details
        .get("worktree_provider_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let classification = error
        .details
        .get("worktree_provider_call_classification")
        .and_then(Value::as_str)
        .unwrap_or_else(|| error.code.as_str())
        .to_string();
    let phase = error
        .details
        .get("worktree_provider_phase")
        .and_then(Value::as_str)
        .unwrap_or("worktree_preflight")
        .to_string();
    WorktreeQueueCreateFailure {
        code: error.code.as_str().to_string(),
        classification,
        phase,
        message: error.message.clone(),
        provider_id,
        details: error.details.clone(),
    }
}

/// Validate a prospective native worktree creation and return the exact path
/// that `create` will use, without creating a branch, checkout, or record.
pub fn planned_create_path(
    component_id: &str,
    source_checkout: &Path,
    branch: &str,
    from: &str,
) -> Result<String> {
    git::run_git(
        source_checkout,
        &["rev-parse", "--verify", &format!("{from}^{{commit}}")],
        "git rev-parse --verify",
    )?;
    let parent = source_checkout.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source checkout has no parent: {}",
            source_checkout.display()
        ))
    })?;
    let path = parent.join(handle_for_branch(component_id, branch));
    if path.exists() {
        return Err(Error::validation_invalid_argument(
            "branch",
            "Task worktree path already exists",
            Some(path.display().to_string()),
            Some(vec![
                "Use a unique branch name or remove the existing task worktree".to_string(),
            ]),
        ));
    }
    refuse_claimed_branch(component_id, source_checkout, branch)?;
    Ok(path.display().to_string())
}

/// Refuse creating `branch` for `component_id` when another Git worktree holds
/// the branch and `create` would refuse it. Read-only: a stale or finished
/// claimant that creation would reclaim passes.
pub fn refuse_claimed_branch(
    component_id: &str,
    source_checkout: &Path,
    branch: &str,
) -> Result<()> {
    let parent = source_checkout.parent().ok_or_else(|| {
        Error::internal_unexpected(format!(
            "source checkout has no parent: {}",
            source_checkout.display()
        ))
    })?;
    store_ops::refuse_claimed_branch(
        &metadata_dir()?,
        source_checkout,
        branch,
        &parent.join(handle_for_branch(component_id, branch)),
    )
}

use queue_ops::*;

#[cfg(test)]
mod tests;
