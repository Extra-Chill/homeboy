use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::super::validation_dependencies::RunnerValidationDependencySyncOutput;
use super::super::RunnerWorkspaceLease;
use super::snapshot::WorkspaceContentManifest;
use homeboy_core::resource_lifecycle_index::ResourceLifecycleRecord;
use homeboy_core::source_snapshot::SourceSnapshot;

pub(crate) const DEFAULT_EXCLUDES: &[&str] = &[
    ".git",
    ".git/**",
    ".homeboy-build",
    ".homeboy-build/**",
    ".homeboy-bin",
    ".homeboy-bin/**",
    "._*",
    "**/._*",
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_rsa",
    "id_ed25519",
    ".ssh",
    ".ssh/**",
    "*.p12",
    "*.pfx",
];

/// Secret-shaped patterns in [`DEFAULT_EXCLUDES`]. They exist to keep stray
/// local credentials off runners, not to drop committed repository content.
pub(crate) const SECRET_EXCLUDES: &[&str] = &[
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_rsa",
    "id_ed25519",
    ".ssh",
    ".ssh/**",
    "*.p12",
    "*.pfx",
];

/// [`DEFAULT_EXCLUDES`] scoped to a source checkout (#15303).
///
/// A secret pattern that also matches a *tracked* file (e.g. data-machine's
/// `tests/fixtures/service-account/test-key.pem`) silently dropped committed
/// content from every Lab materialization. When the checkout tracks a match,
/// the glob is replaced by explicit root-anchored excludes for only the
/// untracked matches, so committed files ship and stray local keys still do
/// not. Outside a Git checkout, or when nothing tracked matches, the defaults
/// are returned unchanged.
pub(crate) fn default_excludes_for(path: &std::path::Path) -> Vec<String> {
    let defaults = DEFAULT_EXCLUDES
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    let Some(tracked) = git_paths(path, &["ls-files", "-z"]) else {
        return defaults;
    };
    let untracked = git_paths(path, &["ls-files", "--others", "-z"]).unwrap_or_default();
    let matches = |pattern: &str, relative: &str| {
        super::snapshot::is_excluded(path, &path.join(relative), &[pattern.to_string()], &[])
    };
    let mut excludes = Vec::with_capacity(defaults.len());
    for pattern in defaults {
        let scoped = SECRET_EXCLUDES.contains(&pattern.as_str())
            && tracked.iter().any(|file| matches(&pattern, file));
        if !scoped {
            excludes.push(pattern);
            continue;
        }
        for file in untracked.iter().filter(|file| matches(&pattern, file)) {
            let anchored = format!("./{file}");
            if !excludes.contains(&anchored) {
                excludes.push(anchored);
            }
        }
    }
    excludes
}

fn git_paths(path: &std::path::Path, args: &[&str]) -> Option<Vec<String>> {
    let output = homeboy_core::git::run_git_output(path.as_ref(), args, "git").ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| String::from_utf8_lossy(entry).into_owned())
            .collect(),
    )
}

pub use homeboy_lab_contract::RunnerWorkspaceSyncOptions;
pub use homeboy_runner_contract::RunnerWorkspaceSyncMode;

#[derive(Debug, Clone, Serialize)]
pub struct RunnerWorkspaceSyncOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub local_path: String,
    pub remote_path: String,
    pub materialization_plan: RunnerWorkspaceMaterializationPlan,
    pub current_workspace: RunnerWorkspaceCurrentSummary,
    pub workspace_lease: RunnerWorkspaceLease,
    pub resource_lifecycle: ResourceLifecycleRecord,
    pub sync_mode: RunnerWorkspaceSyncMode,
    pub snapshot_identity: String,
    /// Controller inventory and digest captured together during sync.
    #[serde(skip)]
    pub content: Option<(super::snapshot::WorkspaceContentManifest, String)>,
    /// Opaque capability for resolving this exact physical snapshot in a later
    /// runner command. Callers must not parse it as a path or source identity.
    pub workspace_ref: String,
    /// Opaque lease used by `runner workspace update`; distinct from the
    /// deterministic source snapshot identity.
    pub prepared_workspace_lease: Option<String>,
    #[serde(flatten)]
    pub counts: ByteFileCounts,
    pub excludes: Vec<String>,
    pub includes: Vec<String>,
    pub workspace_cleanliness: String,
    pub validation_dependencies: Vec<RunnerValidationDependencySyncOutput>,
}

/// Options for advancing a prepared snapshot by its opaque snapshot lease.
#[derive(Debug, Clone)]
pub struct RunnerWorkspaceUpdateOptions {
    pub path: String,
    pub lease: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceUpdateOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub lease: String,
    pub remote_path: String,
    /// Actual source snapshot identity before the first prepared-workspace
    /// update. This is intentionally distinct from the opaque input lease.
    pub original_snapshot_identity: String,
    pub original_workspace_lease: String,
    pub resulting_snapshot_identity: String,
    pub original_prepared_snapshot_identity: String,
    pub update_lineage: Vec<String>,
    pub changed_paths: Vec<String>,
    pub deleted_paths: Vec<String>,
    pub retained_prepared_assets: bool,
    pub exec_command: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceMaterializationContract {
    pub workspace_root: String,
    pub local_path: String,
    pub local_basename: String,
    pub remote_path: String,
    pub sync_mode: RunnerWorkspaceSyncMode,
    pub identity: String,
    pub path_strategy: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_isolation_token: Option<String>,
    pub declared_inputs: RunnerWorkspaceDeclaredInputs,
    pub source_provenance: RunnerWorkspaceSourceProvenance,
    pub dirty_policy: RunnerWorkspaceDirtyPolicy,
    pub output_paths: RunnerWorkspaceOutputPaths,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller_git_bundle: Option<ControllerGitBundleProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_materialization_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_transfer: Option<SnapshotTransferStats>,
    /// Git bundle payload sent by gate materialization, excluding tar and patch bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_bytes: Option<u64>,
}

/// Content accounting for a snapshot transport. `reused` is linked from the
/// compatible immutable seed; `transferred` is copied from the controller.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SnapshotTransferStats {
    pub missing_blobs: u64,
    pub missing_bytes: u64,
    pub total_blobs: u64,
    pub total_bytes: u64,
    pub reused: ByteFileCounts,
    pub transferred: ByteFileCounts,
    pub final_size: ByteFileCounts,
}

/// Git checkout producers share these wire labels with the harvest verifier.
/// Keep transport labels separate from the requested workspace sync mode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GitMaterializationMode {
    Git,
    ControllerBundle,
    RunnerOriginFetch,
    RunnerObjectCache,
    PreparedSourceView,
}

impl GitMaterializationMode {
    const LABELS: [(Self, &'static str); 5] = [
        (Self::Git, "git"),
        (Self::ControllerBundle, "controller_bundle"),
        (Self::RunnerOriginFetch, "runner_origin_fetch"),
        (Self::RunnerObjectCache, "runner_object_cache"),
        (Self::PreparedSourceView, "prepared_source_view"),
    ];

    pub(super) fn as_str(self) -> &'static str {
        Self::LABELS
            .iter()
            .find_map(|&(mode, label)| (mode == self).then_some(label))
            .expect("registered Git materialization mode")
    }

    pub(super) fn from_label(label: &str) -> Option<Self> {
        Self::LABELS
            .iter()
            .find_map(|&(mode, name)| (name == label).then_some(mode))
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ControllerGitBundleProvenance {
    pub provenance: &'static str,
    pub source_sha: String,
    pub source_refs: Vec<String>,
    /// Commits the runner's object cache already held, excluded from the
    /// transferred bundle. Empty when the complete closure was transferred.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prerequisites: Vec<String>,
    pub sha256: String,
    pub cleanup_owner: &'static str,
    pub cleanup_ttl: &'static str,
}

pub type RunnerWorkspaceMaterializationPlan = RunnerWorkspaceMaterializationContract;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceDeclaredInputs {
    pub path: String,
    pub mode: RunnerWorkspaceSyncMode,
    pub controller_routed_git: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_since_base: Option<String>,
    /// Original requested base when execution degrades to a mode that cannot
    /// truthfully honor changed-since scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_changed_since_base: Option<String>,
    pub git_fetch_refs: Vec<String>,
    pub snapshot_includes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceSourceProvenance {
    pub local_path: String,
    pub local_basename: String,
    pub identity: String,
    pub path_strategy: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceDirtyPolicy {
    pub allow_dirty_lab_workspace: bool,
    pub workspace_cleanliness: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceOutputPaths {
    pub workspace_root: String,
    pub lab_workspaces_root: String,
    pub remote_path: String,
    pub artifact_dir: String,
}

impl RunnerWorkspaceOutputPaths {
    pub(crate) fn for_remote_path(workspace_root: &str, remote_path: &str) -> Self {
        let workspace_root = workspace_root.trim_end_matches('/').to_string();
        Self {
            lab_workspaces_root: format!("{workspace_root}/_lab_workspaces"),
            workspace_root,
            remote_path: remote_path.to_string(),
            artifact_dir: homeboy_lab_contract::lab_workspace_artifact_dir(remote_path),
        }
    }
}

impl RunnerWorkspaceMaterializationContract {
    #[allow(clippy::too_many_arguments)]
    pub fn from_sync_options(
        workspace_root: &str,
        local_path: &str,
        local_basename: &str,
        remote_path: &str,
        identity: &str,
        path_strategy: &'static str,
        options: &RunnerWorkspaceSyncOptions,
        snapshot_includes: &[String],
        workspace_cleanliness: &str,
    ) -> Self {
        let workspace_root = workspace_root.trim_end_matches('/').to_string();
        let run_isolation_token = options
            .run_isolation_token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
            .map(ToString::to_string);
        Self {
            workspace_root: workspace_root.clone(),
            local_path: local_path.to_string(),
            local_basename: local_basename.to_string(),
            remote_path: remote_path.to_string(),
            sync_mode: options.mode,
            identity: identity.to_string(),
            path_strategy,
            run_isolation_token: run_isolation_token.clone(),
            declared_inputs: RunnerWorkspaceDeclaredInputs {
                path: options.path.clone(),
                mode: options.mode,
                controller_routed_git: options.controller_routed_git,
                changed_since_base: options.changed_since_base.clone(),
                requested_changed_since_base: None,
                git_fetch_refs: options.git_fetch_refs.clone(),
                snapshot_includes: snapshot_includes.to_vec(),
            },
            source_provenance: RunnerWorkspaceSourceProvenance {
                local_path: local_path.to_string(),
                local_basename: local_basename.to_string(),
                identity: identity.to_string(),
                path_strategy,
            },
            dirty_policy: RunnerWorkspaceDirtyPolicy {
                allow_dirty_lab_workspace: options.allow_dirty_lab_workspace,
                workspace_cleanliness: workspace_cleanliness.to_string(),
            },
            output_paths: RunnerWorkspaceOutputPaths::for_remote_path(&workspace_root, remote_path),
            controller_git_bundle: None,
            actual_materialization_mode: None,
            fallback_reason: None,
            snapshot_transfer: None,
            bundle_bytes: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_parts(
        workspace_root: &str,
        local_path: &str,
        local_basename: &str,
        remote_path: &str,
        sync_mode: RunnerWorkspaceSyncMode,
        identity: &str,
    ) -> Self {
        let options = RunnerWorkspaceSyncOptions {
            path: local_path.to_string(),
            mode: sync_mode,
            allow_dirty_lab_workspace: false,
            ..Default::default()
        };
        Self::from_sync_options(
            workspace_root,
            local_path,
            local_basename,
            remote_path,
            identity,
            "workspace_root_lab_workspaces_sanitized_basename_identity_digest",
            &options,
            &[],
            match sync_mode {
                RunnerWorkspaceSyncMode::Git => "clean_remote_required",
                RunnerWorkspaceSyncMode::SnapshotGit => "snapshot_synthetic_git_unique_workspace",
                RunnerWorkspaceSyncMode::Snapshot => "snapshot_unique_workspace",
            },
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunnerWorkspacePullOptions {
    pub remote_path: String,
    pub includes: Vec<String>,
    pub to: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePullPlan {
    pub runner_id: String,
    pub remote_path: String,
    pub includes: Vec<String>,
    pub local_destination: String,
    pub remote_sources: Vec<String>,
    pub allowed_roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePullOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub remote_path: String,
    pub includes: Vec<String>,
    pub local_destination: String,
    pub remote_sources: Vec<String>,
    pub allowed_roots: Vec<String>,
    pub dry_run: bool,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceListOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub workspace_root: String,
    pub lab_workspaces_root: String,
    pub workspaces: Vec<RunnerWorkspaceListEntry>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceListEntry {
    pub remote_path: String,
    pub exec_command: String,
}

#[derive(Debug, Clone, Default)]
pub struct RunnerWorkspacePruneOptions {
    pub apply: bool,
    pub min_age_hours: u64,
    pub limit: usize,
    pub passes: usize,
    /// Opaque cursor returned by a prior incomplete workspace-prune scan.
    pub cursor: Option<String>,
    /// Continue pages in one bounded invocation, persisting each completed page.
    pub converge: bool,
    /// Resume the durable convergence receipt for this runner and policy.
    pub resume: bool,
    /// Optional wall-clock budget for a convergence invocation.
    pub max_wall_time_seconds: Option<u64>,
    /// Caller-owned deadline. The invocation always makes one page of
    /// progress, then checks it before each further remote scan, candidate
    /// deletion, and pass; a stopped page resumes from its cursor.
    pub deadline: Option<std::time::Instant>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub dry_run: bool,
    pub workspace_root: String,
    pub lab_workspaces_root: String,
    pub min_age_hours: u64,
    pub candidates: Vec<RunnerWorkspacePruneEntry>,
    pub removed: Vec<RunnerWorkspacePruneEntry>,
    pub skipped: Vec<RunnerWorkspacePruneSkippedEntry>,
    /// Candidates withheld because a runner job, lifecycle lease, or process owns them.
    pub skipped_live_count: usize,
    /// Candidates withheld because Homeboy could not prove their liveness state.
    pub skipped_unknown_count: usize,
    /// Capacity withheld by liveness evidence, grouped by its exact reason.
    pub withheld_by_liveness_reason: Vec<RunnerWorkspacePruneWithheldReason>,
    /// Inspected entries kept because their owner is still accountable, grouped
    /// by reason. With candidates and `skipped`, every inspected entry is
    /// accounted for.
    pub retained_by_reason: Vec<RunnerWorkspacePruneRetainedReason>,
    pub inspect_command: String,
    pub stop_command: String,
    pub reconcile_command: String,
    /// Number of top-level Lab workspace entries inspected during this invocation.
    pub scanned_workspace_count: usize,
    /// Whether the inspected window reached the end of the workspace root.
    pub scan_complete: bool,
    /// Opaque cursor for resuming strictly after the last inspected workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_cursor: Option<String>,
    /// Candidate totals are limited to the first bounded scan window.
    pub total_candidate_count: usize,
    pub total_candidate_bytes: u64,
    pub total_removed_bytes: u64,
    pub total_candidate_inodes: u64,
    pub total_removed_inodes: u64,
    pub remaining_candidate_count: usize,
    pub remaining_candidate_bytes: u64,
    /// `has_more` includes an incomplete scan, so remaining totals can be partial.
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub drain_command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub convergence: Option<RunnerWorkspacePruneConvergence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerWorkspacePrunePageReceipt {
    pub pass: usize,
    pub cursor_before: Option<String>,
    pub cursor_after: Option<String>,
    pub scanned_workspace_count: usize,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub reclaimed_bytes: u64,
    pub scan_complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneConvergence {
    pub receipt_path: String,
    pub pass_count: usize,
    pub cursor_history: Vec<Option<String>>,
    pub inspected_count: usize,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub verified_reclaimed_bytes: u64,
    pub terminal_reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
    pub page_receipts: Vec<RunnerWorkspacePrunePageReceipt>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneEntry {
    pub remote_path: String,
    pub source_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_identity: Option<String>,
    pub age_seconds: u64,
    pub bytes: u64,
    /// Unknown if the runner cannot measure inodes within the scan budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inodes: Option<u64>,
    /// Who owns the entry: `run:<id>`, `job:<id>`, `source:<path>`, or
    /// `unrecorded` when no owner was ever written.
    pub owner: String,
    pub reason: String,
    pub liveness: RunnerWorkspaceLivenessEvidence,
}

/// One Lab workspace's owner and whether that owner lets it be reclaimed.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceClassification {
    pub runner_id: String,
    pub remote_path: String,
    /// `run:<id>`, `job:<id>`, `source:<path>`, or `unrecorded`.
    pub owner: String,
    /// `reclaimable`, `retained`, or `unknown`.
    pub state: &'static str,
    pub reason: String,
    /// Retention window applied, in hours (the cleanup runner minimum age).
    pub retention_hours: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inodes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceLivenessEvidence {
    /// `inactive` is the only state eligible for bulk deletion.
    pub state: String,
    /// Bounded, exact ownership observations; never an unbounded process dump.
    pub observations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneSkippedEntry {
    pub remote_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneRetainedReason {
    pub reason: String,
    pub workspace_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspacePruneWithheldReason {
    pub reason: String,
    pub workspace_count: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RunnerWorkspaceSnapshotFilters {
    pub repo: Option<String>,
    pub source_ref: Option<String>,
    pub source_commit: Option<String>,
    pub run_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceSnapshotsOutput {
    pub variant: &'static str,
    pub command: &'static str,
    pub runner_id: String,
    pub workspace_root: String,
    pub lab_workspaces_root: String,
    pub filters: RunnerWorkspaceSnapshotAppliedFilters,
    pub snapshots: Vec<RunnerWorkspaceSnapshotEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_invalid_metadata: Vec<RunnerWorkspaceSnapshotInvalidMetadata>,
}

/// A stale workspace must not prevent discovery of usable snapshots for a
/// different task. Retain bounded diagnostics so operators can repair it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceSnapshotInvalidMetadata {
    pub source: String,
    pub field: &'static str,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceSnapshotAppliedFilters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerWorkspaceSnapshotEntry {
    pub runner_id: String,
    pub repo: String,
    pub local_path: String,
    pub remote_path: String,
    pub sync_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_materialization_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub snapshot_identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_lease: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_ref: Option<String>,
    #[serde(default)]
    pub workspace_generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_prepared_snapshot_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub update_lineage: Vec<String>,
    #[serde(default)]
    pub snapshot_excludes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_manifest: Option<WorkspaceContentManifest>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_remote_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_lifecycle: Option<ResourceLifecycleRecord>,
    pub exec_command: String,
}

/// Validated handoff for one metadata-backed physical runner workspace.
///
/// The ref remains opaque to callers; resolution is the only boundary that
/// turns it into paths and source provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerWorkspaceRefResolution {
    pub workspace_ref: String,
    pub local_path: String,
    pub remote_path: String,
    pub source_snapshot: SourceSnapshot,
    pub(crate) snapshot_excludes: Vec<String>,
    pub(crate) content_manifest: Option<WorkspaceContentManifest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RunnerWorkspaceMetadata {
    pub schema: String,
    pub runner_id: String,
    #[serde(default)]
    pub repo: Option<String>,
    pub local_path: String,
    pub remote_path: String,
    pub sync_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_materialization_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    /// How the source commit reached this runner: a controller Git bundle
    /// (with the cached commits it excluded) or the runner's object cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_transfer: Option<serde_json::Value>,
    pub snapshot_identity: String,
    /// Opaque, single-generation capability for a prepared workspace. Older
    /// metadata intentionally has no lease and is ineligible for mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_lease: Option<String>,
    #[serde(default)]
    pub workspace_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_prepared_snapshot_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub update_lineage: Vec<String>,
    #[serde(default)]
    pub snapshot_excludes: Vec<String>,
    #[serde(default)]
    pub content_manifest: Option<WorkspaceContentManifest>,
    pub synced_at: String,
    #[serde(default)]
    pub source_ref: Option<String>,
    #[serde(default)]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_remote_url: Option<String>,
    #[serde(default)]
    pub source_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub resource_lifecycle: Option<ResourceLifecycleRecord>,
    /// Terminal ownership truth is written by the run-owned cleanup handle.
    /// Older metadata intentionally has no terminal evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub terminal_evidence: Option<RunnerWorkspaceTerminalEvidence>,
}

/// Final workspace disposition recorded by the owner that observed it.
///
/// Kept separate from `ResourceLifecycleRecord` so the stable shared lifecycle
/// schema remains descriptive of the resource while this runner-local metadata
/// captures the terminal execution fact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RunnerWorkspaceTerminalEvidence {
    pub schema: String,
    pub policy: String,
    pub final_outcome: String,
    pub lifecycle_owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclaim_command: Option<String>,
    /// The controller could not observe an authoritative terminal daemon result.
    /// This workspace remains recoverable until its bounded lifecycle expires.
    #[serde(default)]
    pub reconciliation_needed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation_ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<RunnerWorkspaceReconciliation>,
}

/// Exact remote ownership retained when the controller loses an accepted job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RunnerWorkspaceReconciliation {
    pub job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_generation: Option<String>,
    pub reconnect_command: String,
    pub reconcile_command: String,
    pub job_logs_command: String,
}

pub use homeboy_runner_contract::RunnerWorkspaceCurrentSummary;

/// File + byte counts for a synced/snapshotted workspace tree.
///
/// Shared across the workspace-sync and git-dependency materialization outputs
/// so the `files` / `bytes` pair is declared once. Serialized flat via
/// `#[serde(flatten)]` to preserve the historical top-level JSON keys.
// Re-exported so runner-internal call sites resolve.
pub use homeboy_runner_contract::ByteFileCounts;

pub(super) type SnapshotStats = ByteFileCounts;

#[derive(Default)]
pub(super) struct LocalGitState {
    pub(super) commit: Option<String>,
    pub(super) ref_name: Option<String>,
    pub(super) dirty: Option<bool>,
    pub(super) remote_url: Option<String>,
}

pub(super) struct GitSnapshot {
    pub(super) remote_url: String,
    pub(super) head: String,
    pub(super) branch: Option<String>,
    pub(super) changed_since_base: Option<String>,
    pub(super) git_fetch_refs: Vec<String>,
}

pub(crate) fn canonical_workspace_path(path: &str) -> homeboy_core::error::Result<PathBuf> {
    use homeboy_core::error::Error;
    use std::path::Path;

    let expanded = shellexpand::tilde(path).to_string();
    let path = Path::new(&expanded);
    if !path.is_dir() {
        return Err(Error::validation_invalid_argument(
            "path",
            format!("workspace sync path must be an existing directory: {expanded}"),
            None,
            None,
        ));
    }
    path.canonicalize().map_err(|err| {
        Error::internal_io(err.to_string(), Some("canonicalize sync path".to_string()))
    })
}

#[cfg(test)]
mod default_excludes_tests {
    use super::default_excludes_for;

    use homeboy_test_support::git::run as git;

    /// Regression for #15303 cause 1: data-machine tracks
    /// `tests/fixtures/service-account/test-key.pem`, and the `*.pem` secret
    /// exclude dropped it from every Lab materialization.
    #[test]
    fn tracked_secret_shaped_files_ship_but_untracked_ones_stay_excluded() {
        let repo = tempfile::tempdir().expect("repo");
        let fixture = repo.path().join("tests/fixtures");
        std::fs::create_dir_all(&fixture).expect("fixture dir");
        std::fs::write(fixture.join("test-key.pem"), "fixture\n").expect("tracked pem");
        git(repo.path(), &["init", "--quiet"]);
        git(repo.path(), &["add", "--all"]);
        std::fs::write(repo.path().join("stray.pem"), "secret\n").expect("untracked pem");
        std::fs::write(repo.path().join(".env"), "SECRET=1\n").expect("untracked env");

        let excludes = default_excludes_for(repo.path());

        assert!(!excludes.contains(&"*.pem".to_string()), "{excludes:?}");
        assert!(
            excludes.contains(&"./stray.pem".to_string()),
            "{excludes:?}"
        );
        assert!(
            !excludes.iter().any(|value| value.contains("test-key.pem")),
            "{excludes:?}"
        );
        assert!(excludes.contains(&".env".to_string()), "{excludes:?}");
        assert!(excludes.contains(&"*.key".to_string()), "{excludes:?}");

        // Outside Git there is no tracked set to exempt, so every default
        // exclude, including the secret-shaped globs, still applies.
        let dir = tempfile::tempdir().expect("dir");
        let expected = super::DEFAULT_EXCLUDES
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>();
        assert_eq!(default_excludes_for(dir.path()), expected);
    }
}
