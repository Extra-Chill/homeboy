//! Runner workspace synchronization.
//!
//! Materializes a controller-side source checkout into a deterministic remote
//! runner workspace, either by streaming a filtered snapshot tarball or by
//! shipping a git bundle / cloning the remote. Split into concern-focused
//! submodules; this module re-exports the surface consumed elsewhere in the
//! runner subsystem so the historical `workspace::*` paths keep resolving.

mod control;
pub use control::WorkspaceControl;
mod git;
mod materialized;
mod materializer;
mod provenance;
mod pull;
mod snapshot;
mod snapshot_provider;
mod sync;
mod types;
mod util;
pub(crate) use util::ssh_client_for_runner;

pub use pull::{plan_workspace_pull, pull_workspace};
pub(crate) use sync::require_runner_workspace_disk_headroom;
pub(crate) use sync::update_workspace_resource_lifecycle;
#[cfg(test)]
pub(crate) use sync::workspace_resource_lifecycle;
pub(crate) use sync::write_runner_state_file;
#[cfg(test)]
pub(crate) use sync::INVOCATIONS;
pub use sync::{
    classify_workspace, hydrate_prepared_workspace_source_snapshot, lab_host_runner_id,
    lab_host_workspace_roots, list_workspaces, prune_workspaces, reap_run_workspace,
    record_lab_workspace, resolve_workspace_ref, verify_workspace_ref_hydration_source,
    workspace_snapshots,
};
pub use sync::{estimate_cook_materialization, CookMaterializationEstimate};
pub(crate) use sync::{
    lab_host_runner_in_roots, sync_gate_tree, sync_workspace_batch_controlled,
    workspace_snapshot_at_path,
};
pub use sync::{
    materialization_commit, materialization_plan, prune_workspace_blobs, sync_workspace,
    update_workspace,
};
pub(crate) use sync::{save_prepared_source_cache, sync_workspace_with_prepared_source};
pub use types::{
    ByteFileCounts, RunnerWorkspaceClassification, RunnerWorkspaceCurrentSummary,
    RunnerWorkspaceListEntry, RunnerWorkspaceListOutput, RunnerWorkspaceMaterializationContract,
    RunnerWorkspaceMaterializationPlan, RunnerWorkspaceOutputPaths, RunnerWorkspacePruneEntry,
    RunnerWorkspacePruneOptions, RunnerWorkspacePruneOutput, RunnerWorkspacePruneSkippedEntry,
    RunnerWorkspacePullOptions, RunnerWorkspacePullOutput, RunnerWorkspacePullPlan,
    RunnerWorkspaceRefResolution, RunnerWorkspaceSnapshotAppliedFilters,
    RunnerWorkspaceSnapshotEntry, RunnerWorkspaceSnapshotFilters, RunnerWorkspaceSnapshotsOutput,
    RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOptions, RunnerWorkspaceSyncOutput,
    RunnerWorkspaceUpdateOptions, RunnerWorkspaceUpdateOutput,
};

pub(crate) use materialized::{
    MaterializedWorkspace, WorkspaceCleanupPolicy, WorkspaceTerminalOutcome,
};
pub(crate) use provenance::{
    materialize_verified_lab_snapshot_git_baseline, verify_lab_workspace,
    verify_lab_workspace_from_env, verify_lab_workspace_git_root,
};
pub(crate) use snapshot::materialize_snapshot_with_scratch_controlled;
pub(crate) use snapshot::{
    copy_snapshot_to_directory, effective_snapshot_excludes, immutable_replay_snapshot,
    local_snapshot_stats, materialize_snapshot, materialize_snapshot_git, replay_artifact_identity,
    snapshot_identity, workspace_content_hash_algorithm, ImmutableReplaySnapshot,
    WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
};
#[cfg(test)]
pub(crate) use snapshot::{workspace_content_hash, workspace_content_manifest_for_policy};
pub use snapshot::{WorkspaceContentManifest, WorkspaceContentManifestEntry};
pub use snapshot_provider::register as register_workspace_snapshot_provider;
pub(crate) use types::{canonical_workspace_path, default_excludes_for, DEFAULT_EXCLUDES};
pub(crate) use util::{
    parent_remote_path, run_shell_capture, sanitize_path_segment, shell_command_for_runner,
};

#[cfg(test)]
mod tests;
