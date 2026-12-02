use crate::workspace_claim::{WorkspaceClaim, WorkspaceIdentity};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical, portable identity for a managed task worktree. The registry
/// handle and registered component identify the physical allocation; paths and
/// logical agent-task IDs intentionally do not participate.
pub fn task_worktree_workspace_identity(
    component_id: &str,
    handle: &str,
) -> Result<WorkspaceIdentity> {
    WorkspaceIdentity::new("task-worktree", format!("{component_id}/{handle}"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskWorktreeState {
    Active,
    /// The lifecycle owner recorded a terminal disposition and no live run,
    /// lease or claim owns the workspace any more. The checkout may still be on
    /// disk, but it is no longer registry-active: cleanup may reclaim its build
    /// output and, when safe, the worktree itself.
    Terminal,
    Removed,
}

impl TaskWorktreeState {
    /// Whether the record still owns a checkout on disk (it is not retired).
    pub fn holds_checkout(&self) -> bool {
        matches!(self, Self::Active | Self::Terminal)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeLeaseActivity {
    Live,
    Stale,
    Stopped,
}

/// Deterministic local view of the write authority protecting a managed checkout.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeOwnershipProbe {
    pub handle: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    pub lifecycle_state: String,
    pub activity: WorktreeLeaseActivity,
    pub heartbeat_fresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_holders: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CleanupPolicy {
    RemoveWhenSafe,
    PreserveOnFailure,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BranchCleanupIntent {
    #[default]
    DeleteWhenMerged,
    Preserve,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BranchCleanupStatus {
    Merged,
    Unmerged,
    Missing,
    Preserved,
    Unknown,
    Deleted,
}

impl CleanupPolicy {
    pub(super) fn default_for_run(run_id: Option<&str>) -> Self {
        if run_id.is_some() {
            Self::PreserveOnFailure
        } else {
            Self::RemoveWhenSafe
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskWorktreeRecord {
    pub id: String,
    pub component_id: String,
    pub source_checkout: String,
    pub worktree_path: String,
    pub branch: String,
    pub base_ref: String,
    /// Persisted identity bound to the stable registry handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<WorkspaceIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub cleanup_policy: CleanupPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_disposition: Option<String>,
    #[serde(default)]
    pub branch_cleanup_intent: BranchCleanupIntent,
    pub created_at: String,
    pub state: TaskWorktreeState,
    #[serde(default)]
    pub lifecycle_revision: u64,
    /// Immutable terminal evidence is retained on the manifest so reconciliation
    /// remains possible after the controller compacts its run record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_workspace_authority: Option<TerminalWorkspaceAuthorityProof>,
}

pub const TERMINAL_WORKSPACE_AUTHORITY_SCHEMA: &str = "homeboy/terminal-workspace-authority/v1";
pub const TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY: &str = "terminal-workspace-authority";

/// Versioned, portable evidence that every authority which could own a task
/// workspace observed a terminal outcome. This is evidence, not a time fence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalWorkspaceAuthorityProof {
    pub schema: String,
    pub capability: String,
    pub capability_version: u32,
    pub workspace: WorkspaceIdentity,
    pub task_worktree_id: String,
    pub manifest_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub controller_state: String,
    pub controller_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_runner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_runner_job_id: Option<String>,
    pub authority_set: Vec<String>,
    /// Deterministic fingerprint of `authority_set`, retained so a replay can
    /// reject configuration drift without consulting historical receipts.
    pub authority_set_fingerprint: String,
    pub observations: Vec<TerminalWorkspaceAuthorityObservation>,
    pub issued_evidence: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalWorkspaceAuthorityObservation {
    pub authority: String,
    pub capability: String,
    pub capability_version: u32,
    pub status: String,
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
}

impl TerminalWorkspaceAuthorityProof {
    pub fn exact_for(&self, record: &TaskWorktreeRecord, expected_run_id: Option<&str>) -> bool {
        let Ok(workspace) = record.effective_workspace_identity() else {
            return false;
        };
        let mut authorities = self.authority_set.clone();
        authorities.sort();
        authorities.dedup();
        let controller_terminal = matches!(
            self.controller_state.as_str(),
            "Succeeded" | "CandidateRecoverable" | "PartialFailure" | "Failed" | "Cancelled"
        );
        let accepted_binding_matches =
            self.accepted_runner_id.is_some() == self.accepted_runner_job_id.is_some();
        let observation_bindings_match = self.observations.iter().all(|observation| {
            observation.run_id.as_deref() == expected_run_id
                && (observation.authority == "controller"
                    || observation.runner_job_id == self.accepted_runner_job_id)
        });
        let controller_observation_matches = self.observations.iter().any(|observation| {
            observation.authority == "controller"
                && observation.status == "terminal"
                && observation.runner_job_id.is_none()
        });
        let accepted_observation_matches =
            match (&self.accepted_runner_id, &self.accepted_runner_job_id) {
                (Some(runner_id), Some(job_id)) => self.observations.iter().any(|observation| {
                    observation.authority == *runner_id
                        && observation.runner_job_id.as_deref() == Some(job_id)
                }),
                (None, None) => true,
                _ => false,
            };
        self.schema == TERMINAL_WORKSPACE_AUTHORITY_SCHEMA
            && self.capability == TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY
            && self.capability_version == 1
            && self.workspace == workspace
            && self.task_worktree_id == record.id
            && self.manifest_revision == record.lifecycle_revision
            && self.run_id.as_deref() == expected_run_id
            && self
                .issued_evidence
                .iter()
                .any(|evidence| match expected_run_id {
                    Some(run_id) => evidence == &format!("controller-run:{run_id}"),
                    None => evidence == "controller-no-run-id",
                })
            && controller_terminal
            && accepted_binding_matches
            && authorities == self.authority_set
            && authorities
                .first()
                .is_some_and(|authority| authority == "controller")
            && self.authority_set_fingerprint == authority_set_fingerprint(&authorities)
            && self.observations.len() == authorities.len()
            && self.observations.iter().all(|observation| {
                observation.capability == TERMINAL_WORKSPACE_AUTHORITY_CAPABILITY
                    && observation.capability_version == 1
                    && !observation.authority.trim().is_empty()
                    && matches!(observation.status.as_str(), "terminal" | "absent_terminal")
            })
            && self
                .observations
                .iter()
                .map(|observation| &observation.authority)
                .collect::<std::collections::BTreeSet<_>>()
                == authorities.iter().collect()
            && observation_bindings_match
            && controller_observation_matches
            && accepted_observation_matches
    }
}

pub fn authority_set_fingerprint(authorities: &[String]) -> String {
    // Terminated, not separated: the authority set is variable-length, so a
    // trailing separator after every element is what keeps it unambiguous.
    homeboy_engine_primitives::content_hash::nul_terminated_digest(authorities)
}

impl TaskWorktreeRecord {
    pub fn effective_workspace_identity(&self) -> Result<WorkspaceIdentity> {
        let derived = task_worktree_workspace_identity(&self.component_id, &self.id)?;
        let identity = self.workspace_identity.as_ref().ok_or_else(|| {
            crate::error::Error::validation_invalid_argument(
                "workspace_identity",
                "task worktree manifest is missing its identity",
                Some(self.id.clone()),
                None,
            )
        })?;
        identity.verify()?;
        if identity != &derived {
            return Err(crate::error::Error::validation_invalid_argument(
                "workspace_identity",
                "task worktree manifest identity conflicts with its stable handle and component",
                Some(self.id.clone()),
                None,
            ));
        }
        Ok(identity.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdoptedWorkspaceRecord {
    pub handle: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<serde_json::Value>,
    pub created_at: String,
    pub state: TaskWorktreeState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // Registry records are returned by value.
pub enum WorkspaceRefRecord {
    Task(TaskWorktreeRecord),
    Adopted(AdoptedWorkspaceRecord),
}

impl WorkspaceRefRecord {
    pub fn handle(&self) -> &str {
        match self {
            WorkspaceRefRecord::Task(record) => &record.id,
            WorkspaceRefRecord::Adopted(record) => &record.handle,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            WorkspaceRefRecord::Task(record) => &record.worktree_path,
            WorkspaceRefRecord::Adopted(record) => &record.path,
        }
    }

    pub fn state(&self) -> &TaskWorktreeState {
        match self {
            WorkspaceRefRecord::Task(record) => &record.state,
            WorkspaceRefRecord::Adopted(record) => &record.state,
        }
    }

    pub fn source_kind(&self) -> &'static str {
        match self {
            WorkspaceRefRecord::Task(_) => "task_worktree",
            WorkspaceRefRecord::Adopted(_) => "adopted_workspace",
        }
    }

    pub fn provenance(&self) -> Option<&serde_json::Value> {
        match self {
            WorkspaceRefRecord::Task(_) => None,
            WorkspaceRefRecord::Adopted(record) => record.provenance.as_ref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeSafetyReport {
    pub dirty: bool,
    pub unpushed_commits: u32,
    pub primary_checkout: bool,
    pub path_contained: bool,
    pub worktree_missing: bool,
    /// True when the recorded source checkout is gone too. Together with
    /// `worktree_missing` this marks an orphan record: nothing exists on disk,
    /// so `homeboy worktree remove <handle>` retires it as metadata only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub source_checkout_missing: bool,
    pub safe: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCreateAction {
    Created,
    Existing,
    Restored,
    /// A removed record held the handle; creation allocated it afresh.
    Superseded,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeCreateEvidence {
    pub task_worktree_id: String,
    pub component_id: String,
    pub source_checkout: String,
    pub worktree_path: String,
    pub branch: String,
    pub workspace_identity: WorkspaceIdentity,
    pub git_registration: String,
}

/// A finished task worktree removed at create because it held the declared
/// branch at another path.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeReclaimedClaimant {
    #[serde(flatten)]
    pub claimant: WorktreeCreateEvidence,
    /// Snapshot of the claimant's residue when it was not clean and pushed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserved_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCreateReconciliation {
    pub action: WorktreeCreateAction,
    pub previous: WorktreeCreateEvidence,
    pub current: WorktreeCreateEvidence,
}

/// What creation did with an unrecorded checkout occupying its path (#20023).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOrphanAction {
    /// Git proved nothing would be lost; the checkout was removed.
    Reclaimed,
    /// Its unique work was snapshotted to `preserved_ref`, then removed.
    Preserved,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeOrphanDisposition {
    pub path: String,
    pub action: WorktreeOrphanAction,
    /// Why the checkout was not reclaimable as-is; empty when reclaimed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// A ref in the source repository whose commit holds the checkout's
    /// tracked and untracked changes on top of its `HEAD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCreateOutput {
    pub record: TaskWorktreeRecord,
    /// Finalized task worktrees removed because they held the declared branch
    /// at another path.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reclaimed_claimants: Vec<WorktreeReclaimedClaimant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<WorktreeCreateReconciliation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphan: Option<WorktreeOrphanDisposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_freshness: Option<WorktreeHandoffFreshness>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeHandoffFreshness {
    pub status: String,
    pub proof: WorktreeHandoffFreshnessProof,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeHandoffFreshnessProof {
    pub schema: String,
    pub proof_id: String,
    pub handle: String,
    pub worktree_sha: String,
    pub resolved_base_ref: String,
    pub resolved_base_sha: String,
    pub remote_default_ref: String,
    pub remote_default_sha: String,
    pub remote_default_advertised_sha: String,
    pub verified_at: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeImportOptions {
    pub component_id: String,
    pub handle: String,
    pub path: String,
    pub branch: String,
    pub base_ref: String,
    pub task_url: Option<String>,
    pub owner_run_ref: Option<String>,
    pub cleanup_policy: CleanupPolicy,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeImportOutput {
    pub record: TaskWorktreeRecord,
    pub imported: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeAdoptOutput {
    pub record: AdoptedWorkspaceRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeListOutput {
    pub worktrees: Vec<TaskWorktreeRecord>,
    /// Opaque continuation supplied for this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub limit: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<WorktreeListDiagnostic>,
}

/// A record-scoped failure retained by `worktree list` while unaffected records
/// remain available to operators.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeListDiagnostic {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_path: Option<String>,
    pub details: serde_json::Value,
}

impl WorktreeListDiagnostic {
    pub(crate) fn from_error(
        error: Error,
        record_id: Option<String>,
        record_path: Option<String>,
    ) -> Self {
        Self {
            code: error.code.as_str().to_string(),
            message: error.message,
            record_id,
            record_path,
            details: error.details,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeInventoryOutput {
    pub schema: &'static str,
    pub authorization: WorktreeInventoryAuthorization,
    /// Exact bounded retry command when apply authority time is exhausted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply_continuation: Option<String>,
    /// The task-worktree page starts strictly after this sorted record ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub limit: usize,
    pub total: usize,
    pub truncated: bool,
    /// Cross-tab counts describe `records`, never the uninspected registry remainder.
    pub cross_tab_scope: &'static str,
    pub cross_tab: WorktreeInventoryCrossTab,
    pub records: Vec<WorktreeInventoryRecord>,
    /// Malformed manifests encountered within this physical page. Their names
    /// remain valid keyset boundaries, so a corrupt record cannot stall a walk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<WorktreeListDiagnostic>,
    pub adopted: WorktreeAdoptedInventoryPage,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeInventoryAuthorization {
    Preview,
    ExplicitApply,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct WorktreeInventoryCrossTab {
    pub active_path_present: usize,
    pub active_path_missing: usize,
    pub terminal_path_present: usize,
    pub terminal_path_missing: usize,
    pub removed_path_present: usize,
    pub removed_path_missing: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeInventoryRecord {
    pub record: TaskWorktreeRecord,
    pub path_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_active: Option<MissingActiveWorktree>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<WorktreeReconciliationResult>,
}

/// A typed, record-scoped reason an authority cannot reconcile one missing
/// task worktree. Only that record is preserved; the rest of the page proceeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeAuthorityRefusal {
    pub reason: MissingActiveWorktreeReason,
    pub detail: String,
}

pub trait WorktreeReconciliationAuthority {
    /// Controller-local, bounded, non-mutating evidence that this authority
    /// cannot reconcile `record`. Preview reports it and apply never acquires
    /// a claim for a refused record.
    fn local_refusal(&self, _record: &TaskWorktreeRecord) -> Option<WorktreeAuthorityRefusal> {
        None
    }

    /// Acquires an owner-issued admission fence before the registry write lease.
    /// Implementations must pass this deadline to every remote authority call.
    fn acquire(
        &self,
        record: &TaskWorktreeRecord,
        deadline: std::time::Instant,
    ) -> Result<WorktreeLivenessAuthority>;

    /// Revalidates the opaque fence at the owner. This is intentionally outside
    /// the task-worktree registry lease because it can be a network operation.
    fn validate(
        &self,
        _record: &TaskWorktreeRecord,
        _claim: &WorkspaceClaim,
        _deadline: std::time::Instant,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Performs only controller-local checks while the registry write lease is
    /// held. Implementations must not contact runner authorities here.
    fn ready_to_commit(&self, _claim: &WorkspaceClaim) -> bool {
        false
    }

    fn requires_terminal_workspace_authority_proof(&self) -> bool {
        false
    }

    /// Releases the owner-issued fence after the conditional registry mutation.
    fn release(&self, _claim: &WorkspaceClaim, _deadline: std::time::Instant) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeLivenessAuthority {
    Terminal {
        claim: WorkspaceClaim,
        provenance: String,
    },
    Live {
        provenance: String,
    },
    Incomplete {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeReconciliationResult {
    pub action: WorktreeReconciliationAction,
    pub provenance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeReconciliationAction {
    Reconciled,
    Preserved,
    Refused,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AdoptedWorkspaceInventoryRecord {
    pub record: AdoptedWorkspaceRecord,
    pub path_exists: bool,
    pub reason: MissingActiveWorktreeReason,
    pub continuation: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeAdoptedInventoryPage {
    pub cursor: Option<String>,
    pub next_cursor: Option<String>,
    pub total: usize,
    pub truncated: bool,
    pub records: Vec<AdoptedWorkspaceInventoryRecord>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MissingActiveWorktree {
    pub reason: MissingActiveWorktreeReason,
    pub local_evidence: WorktreeInventoryLocalEvidence,
    pub continuation: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeInventoryLocalEvidence {
    pub source_checkout_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unpushed_branch_commits: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MissingActiveWorktreeReason {
    PreserveOnFailure,
    SourceCheckoutUnavailable,
    SourceDirty,
    UnpushedBranch,
    BranchEvidenceUnavailable,
    RequiresAuthoritativeLiveness,
    LiveRun,
    /// A runner may hold a claim on this workspace; reconciling it would
    /// require a remote claim release that bounded inventory does not perform.
    RemoteClaimReleaseUnsupported,
    /// No controller-local evidence proves the owning run terminal.
    TerminalAuthorityUnavailable,
    AdoptedWorkspace,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeInventoryOptions {
    pub limit: usize,
    pub cursor: Option<String>,
    pub adopted_cursor: Option<String>,
    pub apply: bool,
    /// Testable monotonic deadline for the complete apply page. Production
    /// callers leave this unset and use the bounded default.
    pub apply_deadline: Option<std::time::Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeListOptions {
    pub limit: usize,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeStatusOutput {
    pub record: TaskWorktreeRecord,
    /// Removal safety for the checkout an active record owns. A removed record
    /// owns no checkout, so it is reported without inspecting its old path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety: Option<WorktreeSafetyReport>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeRemoveOutput {
    pub record: TaskWorktreeRecord,
    pub safety: WorktreeSafetyReport,
    pub branch_cleanup: WorktreeBranchCleanupReport,
    pub removed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCleanupOutput {
    pub dry_run: bool,
    pub counts: WorktreeCleanupCounts,
    pub candidates: Vec<WorktreeCleanupCandidate>,
    pub removed: Vec<WorktreeRemoveOutput>,
    pub skipped: Vec<WorktreeCleanupSkipped>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct WorktreeCleanupCounts {
    /// Records represented by `candidates`, which cleanup can act on directly.
    pub candidates: usize,
    pub removed: usize,
    pub skipped: usize,
    /// Missing active worktrees that require inventory reconciliation authority
    /// before cleanup can make progress.
    pub reconciliation_blockers: usize,
    pub branch_delete_candidates: usize,
    pub branches_deleted: usize,
    pub unmerged_branches: usize,
    /// Measured bytes of all candidates.
    pub estimated_bytes: u64,
    /// Measured bytes of the candidates this pass removed.
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCleanupCandidate {
    pub record: TaskWorktreeRecord,
    pub safety: WorktreeSafetyReport,
    pub branch_cleanup: WorktreeBranchCleanupReport,
    /// Measured on-disk bytes; a lower bound when the deadline cut the
    /// measurement short.
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeBranchCleanupReport {
    pub branch: String,
    pub base_ref: String,
    pub intent: BranchCleanupIntent,
    pub status: BranchCleanupStatus,
    pub safe_delete: bool,
    pub deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub cleanup_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeCleanupSkipped {
    pub record: TaskWorktreeRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety: Option<WorktreeSafetyReport>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeCreateOptions {
    pub component_id: String,
    pub branch: String,
    pub from: Option<String>,
    pub task_url: Option<String>,
    pub run_id: Option<String>,
    pub cleanup_policy: Option<CleanupPolicy>,
    pub require_handoff_freshness: bool,
    /// Path of the checkout the caller already resolved for this component.
    ///
    /// When set, the component is resolved from this path rather than by id
    /// alone. Callers that hold a resolved component must pass it: resolving
    /// by id alone relies on a local registry or on the process's current
    /// directory, and neither exists in CI (#14952).
    pub source_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeAdoptOptions {
    pub handle: String,
    pub path: String,
    pub kind: Option<String>,
    pub provenance: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct WorktreeRemoveOptions {
    pub id: String,
    pub force: bool,
    pub cleanup_branch: bool,
    pub allow_unmerged_branch: bool,
    /// Why the reaper removed this workspace, recorded in the reaping audit.
    pub reason: Option<String>,
    /// Which session/run invoked the reaper, recorded in the reaping audit.
    pub reaper: Option<String>,
}

/// One durable reaping fact appended when a task worktree is removed.
///
/// The reaping audit answers "what was removed, by which session/run, and why"
/// after the fact, so a victim of reclamation — or an operator investigating
/// reclaimed disk space — can attribute the removal instead of finding only a
/// missing directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskWorktreeReapingAudit {
    pub schema: String,
    pub at_ms: u64,
    pub record_id: String,
    pub component_id: String,
    pub worktree_path: String,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub lifecycle_revision: u64,
    pub force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reaper: Option<String>,
    pub removed: bool,
    pub branch_deleted: bool,
}

#[derive(Debug, Clone)]
pub struct WorktreeReclaimOptions {
    pub dry_run: bool,
    pub limit: usize,
    pub cleanup_branches: bool,
    pub allow_unmerged_branches: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeReclaimCandidate {
    pub record: TaskWorktreeRecord,
    pub reclaimable: bool,
    pub live_owners: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclaimable_bytes: Option<u64>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeReclaimSkipped {
    pub record: TaskWorktreeRecord,
    pub live_owners: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclaimable_bytes: Option<u64>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeReclaimRemoved {
    pub remove: WorktreeRemoveOutput,
    pub reclaimed_bytes: Option<u64>,
}

/// One workspace whose expired owner leases were durably released by reclaim.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeStaleLeaseRelease {
    pub workspace: WorkspaceIdentity,
    pub released_owners: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct WorktreeReclaimCounts {
    pub candidates: usize,
    pub removed: usize,
    pub skipped: usize,
    pub reclaimable_bytes: u64,
    pub reclaimed_bytes: u64,
    pub released_stale_leases: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeReclaimOutput {
    pub dry_run: bool,
    pub counts: WorktreeReclaimCounts,
    pub candidates: Vec<WorktreeReclaimCandidate>,
    pub removed: Vec<WorktreeReclaimRemoved>,
    pub skipped: Vec<WorktreeReclaimSkipped>,
    pub released_stale_leases: Vec<WorktreeStaleLeaseRelease>,
    /// Coordination-audit namespace the reaping audit rows are appended to.
    pub audit_namespace: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeCleanupOptions {
    pub force: bool,
    pub dry_run: bool,
    pub cleanup_branches: bool,
    pub allow_unmerged_branches: bool,
    /// Which session/run invoked the reaper, recorded in the reaping audit.
    pub reaper: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeCleanupPageOptions {
    pub cleanup: WorktreeCleanupOptions,
    pub limit: usize,
    pub cursor: Option<String>,
    pub deadline: Option<std::time::Instant>,
}

#[derive(Debug, Clone)]
pub struct WorktreeQueueCreateOptions {
    pub repo: String,
    pub requests: Vec<WorktreeQueueCreateRequest>,
    pub from: String,
    pub dry_run: bool,
    pub retry_after_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct WorktreeQueueCreateRequest {
    pub branch: String,
    pub task_url: Option<String>,
    pub task_ref: Option<String>,
    pub run_id: Option<String>,
    pub provider_lifecycle: Option<crate::worktree_provider::WorktreeProvisionLifecycle>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeQueueCreateOutput {
    pub schema: &'static str,
    pub repo: String,
    pub base_ref: String,
    pub dry_run: bool,
    pub rows: Vec<WorktreeQueueCreateRow>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeQueueCreateRow {
    pub branch: String,
    pub handle: String,
    pub status: WorktreeQueueCreateStatus,
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_lock_holder: Option<WorktreeQueueLockHolder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<WorktreeQueueCreateFailure>,
}

/// Lossless structured cause for a queue row that failed before creation.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeQueueCreateFailure {
    pub code: String,
    pub classification: String,
    pub phase: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub details: Value,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeQueueCreateStatus {
    Queued,
    WouldCreate,
    ActiveLockHolder,
    Created,
    Failed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorktreeQueueLockHolder {
    pub lock_key: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}
