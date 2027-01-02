use homeboy_core::proof::HomeboyProof;
use serde::{Deserialize, Serialize};

use super::*;
pub use crate::agent_task_gate::AgentTaskGateSetupEvidence;
use crate::agent_task_review_dossier::{AgentTaskPublicContract, AgentTaskPublicContractEvidence};
use homeboy_core::git::GitIdentityProof;
use homeboy_core::repository_integrity::RepositoryIntegrityEvidence;

pub const AGENT_TASK_INHERITED_GATE_EVIDENCE_SCHEMA: &str =
    "homeboy/agent-task-inherited-gate-evidence/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskInheritedGateEvidence {
    pub schema: String,
    pub status: String,
    pub source_run_id: String,
    pub promotion_schema: String,
    pub target_worktree: String,
    pub target_path: String,
    pub verified_base: crate::agent_task_promotion::AgentTaskPromotionVerifiedBase,
    pub candidate: crate::agent_task_gate::AgentTaskGateCandidateCheckout,
    pub gate_ids: Vec<String>,
    /// Exact command identity for every visible or private gate, keyed by gate id.
    pub gate_command_sha256: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskGateResult {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskPrFinalizationReport {
    pub schema: String,
    pub run_id: String,
    pub status: homeboy_core::cook_status::CookStatus,
    pub path: String,
    pub base: String,
    pub head: String,
    #[serde(default)]
    pub title: String,
    pub pr_action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub changed_files: Vec<String>,
    /// Manual/inherited check summaries, with caller-supplied status and detail.
    /// Automatic Cook publication leaves this empty; its gate evidence is in `proof.gates`.
    pub gate_results: Vec<AgentTaskGateResult>,
    /// Shared by the publication intent and proof receipt in this report.
    pub proof: HomeboyProof,
    pub publication_intent: AgentTaskPublicationIntent,
    pub publication_proof: AgentTaskPublicationProof,
    pub finalization_outcome: AgentTaskPrFinalizationOutcome,
    /// The independent decision that authorized this publication, when the run
    /// declared an acceptance requirement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<crate::agent_task_lifecycle::AgentTaskAcceptanceRecord>,
    pub review_dossier: AgentTaskReviewDossier,
    pub manual_finalization: bool,
    /// A green promotion receipt inherited after exact candidate binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_gate_evidence: Option<AgentTaskInheritedGateEvidence>,
    /// The published pull request's draft state, recorded when a PR was
    /// created or updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_draft: Option<bool>,
    #[serde(flatten)]
    pub evidence: AgentTaskPrEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrFinalizationOutcome {
    #[serde(default = "finalization_outcome_schema")]
    pub schema: String,
    pub run_id: String,
    pub status: String,
    pub publication_status: String,
    pub publication_action: String,
    pub target: AgentTaskPublicationTarget,
    pub base: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    pub committed: bool,
    pub pushed: bool,
    pub published: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskPublicationIntent {
    #[serde(default = "publication_intent_schema")]
    pub schema: String,
    pub run_id: String,
    pub action: String,
    pub target: AgentTaskPublicationTarget,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicationTarget {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_route: Option<AgentTaskPublicationRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Immutable base snapshot used to verify the candidate before publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_base_sha: Option<String>,
    /// Live base SHA observed immediately before publication, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_base_sha: Option<String>,
    /// Commits the live base holds beyond the original gated base, when observable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_base_behind_by: Option<u64>,
    /// How the published commit reconciled with the target's move (#20389).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_base_move: Option<PublicationBaseMove>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// How publication reconciled with the observed target (#20389).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicationBaseMove {
    /// The target still pointed to the gated base.
    Unmoved,
    /// The target advanced by `target_commits` commits disjoint from the
    /// candidate, so re-verification was skipped (#20562).
    Disjoint { target_commits: u64 },
    /// The candidate's gates re-ran green on the moved target.
    Reverified,
    /// The replay had the exact gated tree, so its passing verdict was reused.
    ReusedGates,
    /// A previous target verification was blocked by infrastructure.
    SkippedWithOperatorEvidence,
    /// The PR's checks judge the replay instead of the Cook's gates.
    SkippedForPrCi,
    /// Published on a moved target without re-verification: a manual
    /// finalization, or the draft of a candidate its own gates rejected.
    NotReverified,
}

impl PublicationBaseMove {
    /// The move a recorded publication `target` names, reading publications
    /// recorded before the move had one kind (`publication_base_reverified`,
    /// `publication_base_disjoint_commits`).
    pub(crate) fn of_target(target: &serde_json::Value) -> Option<Self> {
        if let Ok(recorded) = Self::deserialize(&target["publication_base_move"]) {
            return Some(recorded);
        }
        if let Some(target_commits) = target["publication_base_disjoint_commits"].as_u64() {
            return Some(Self::Disjoint { target_commits });
        }
        match target["publication_base_reverified"].as_bool()? {
            true => Some(Self::Reverified),
            false if target["publication_base_sha"] == target["verified_base_sha"] => {
                Some(Self::Unmoved)
            }
            false => Some(Self::NotReverified),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskPublicationProof {
    #[serde(default = "publication_proof_schema")]
    pub schema: String,
    pub run_id: String,
    pub status: String,
    pub intent_schema: String,
    /// Actual remote commit verified after push, not the pre-publication candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_sha: Option<String>,
    pub target: AgentTaskPublicationTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_identity: Option<GitIdentityProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tracking: Option<AgentTaskPublicationGitTracking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<AgentTaskPublicationBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicationGitTracking {
    pub local_branch: String,
    pub remote: String,
    pub upstream_ref: String,
    pub verified_remote_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicationRoute {
    pub route: String,
    pub push_remote: String,
    pub head_repository: String,
}

impl AgentTaskPublicationRoute {
    pub fn pr_head(&self, branch: &str) -> String {
        if self.route == "fork" {
            format!(
                "{}:{branch}",
                self.head_repository.split('/').next().unwrap_or_default()
            )
        } else {
            branch.to_string()
        }
    }
}

/// Immutable identities observed from Git and GitHub after publication.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicationBinding {
    pub candidate_sha: String,
    pub candidate_tree: String,
    pub remote_sha: String,
    pub pr_head_sha: String,
    pub repository: String,
    pub head_repository: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrEvidence {
    pub source_refs: Vec<String>,
    pub artifact_refs: Vec<String>,
    pub attempt_summary: String,
    pub ai_tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_model: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "AgentTaskPrSourceRelationship::is_empty"
    )]
    pub source_relationship: AgentTaskPrSourceRelationship,
    #[serde(default, skip_serializing_if = "AgentTaskPrVerification::is_empty")]
    pub verification: AgentTaskPrVerification,
    #[serde(
        default,
        skip_serializing_if = "AgentTaskPrRuntimeGuardrails::is_empty"
    )]
    pub runtime_guardrails: AgentTaskPrRuntimeGuardrails,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_public_contracts: Vec<AgentTaskPublicContract>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_contract_evidence: Option<AgentTaskPublicContractEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<AgentTaskPrDurableRun>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrSourceRelationship {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_finding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_packet_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

impl AgentTaskPrSourceRelationship {
    pub fn is_empty(&self) -> bool {
        self.related_finding_id.is_none()
            && self.source_packet_id.is_none()
            && self.change_kind.is_none()
            && self.supersedes.is_empty()
            && self.depends_on.is_empty()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrVerification {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targeted_checks_run: Vec<String>,
    /// Dependency setup performed in the immutable manual verification checkout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_hydration: Vec<AgentTaskGateSetupEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targeted_checks_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ci_expected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_reviewer_check: Option<String>,
}

impl AgentTaskPrVerification {
    pub fn is_empty(&self) -> bool {
        self.targeted_checks_run.is_empty()
            && self.dependency_hydration.is_empty()
            && self.targeted_checks_unavailable.is_none()
            && self.ci_expected.is_empty()
            && self.manual_reviewer_check.is_none()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrRuntimeGuardrails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_not_broader_than_packet: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_discriminators: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nearby_contracts_preserved: Vec<String>,
}

impl AgentTaskPrRuntimeGuardrails {
    pub fn is_empty(&self) -> bool {
        self.why_not_broader_than_packet.is_none()
            && self.evidence_discriminators.is_empty()
            && self.nearby_contracts_preserved.is_empty()
    }
}

/// A publication push, recorded before the push runs and held until the
/// publication receipt names the same commit (#21251).
///
/// Recording the intent first leaves no gap in which a process can die with an
/// unrecorded push. It is proof of ownership without a confirmation: the commit
/// was made here for this candidate, so a head branch at exactly `commit` was
/// pushed by this Cook, and a push that never landed matches no live head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicationPush {
    /// The exact commit pushed.
    pub commit: String,
    /// The Cook's own head this push replaces, still live if it never landed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// The gated candidate and base `commit` publishes.
    pub candidate_sha: String,
    pub verified_base_sha: String,
    /// The target `commit` was built on, and how it reconciled with its move.
    pub target: super::PublicationTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_move: Option<super::PublicationBaseMove>,
    pub changed_files: Vec<String>,
    /// The gates re-run on `commit`, when the moved target required it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverified: Option<ReverifiedGates>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReverifiedGates {
    pub gates: Vec<HomeboyGateResult>,
    pub verified_commands: Vec<crate::agent_task_review_dossier::AgentTaskReviewVerifiedCommand>,
}

#[derive(Debug, Clone)]
pub struct AgentTaskPrFinalizationOptions {
    pub path: String,
    /// Component admitted by Cook; publication must not rediscover it from a shared path.
    pub component_id: Option<String>,
    pub run_id: String,
    pub base: String,
    /// Immutable commit SHA recorded before the declared verification gates ran.
    pub verified_base_sha: Option<String>,
    pub head: Option<String>,
    /// The commit this Cook's latest durable publication receipt pushed to its
    /// head; `None` when it never published. A live head at exactly this commit
    /// is the Cook's own, so finalization targets the base branch (#20405).
    pub published_head_sha: Option<String>,
    /// The Cook's latest push that has no publication receipt yet.
    pub pushed: Option<PublicationPush>,
    pub title: String,
    /// Validated Cook form title when no operator title was supplied.
    pub cook_form_title: Option<String>,
    pub commit_message: String,
    pub gate_results: Vec<AgentTaskGateResult>,
    pub normalized_gate_results: Vec<HomeboyGateResult>,

    pub changed_files: Vec<String>,
    pub evidence: AgentTaskPrEvidence,
    pub review_dossier: AgentTaskReviewDossier,
    pub review_profile: AgentTaskReviewProfile,
    /// Manual finalization is an explicit migration mode for work not produced by a durable run.
    pub manual_finalization: bool,
    /// Immutable candidate covered by the gates; manual publication prepares a tree locally.
    pub candidate: Option<crate::agent_task::AgentTaskCandidate>,
    pub expected_candidate_tree: Option<String>,
    pub verified_candidate_tree: Option<String>,
    /// Set only after finalization validates a durable green promotion receipt.
    pub inherited_gate_evidence: Option<AgentTaskInheritedGateEvidence>,
    pub protected_branches: Vec<String>,
    /// Create a draft PR for a new publication. Existing PR state is preserved.
    pub draft_pr: bool,
    /// Explicit exhausted-Cook publication mode; waives only the green-gate requirement.
    pub gate_failed_draft: bool,
    /// Inputs for a retry of moved-target gates, not a replacement candidate proof.
    pub reverification: Option<crate::agent_task_service::CookRegateInputs>,
    /// Authorization to publish a green candidate's replay without re-running its gates.
    pub reverification_skip: Option<PublicationReverificationSkip>,
    /// `ready` marks a draft PR ready once its head is the pushed candidate;
    /// it never overrides a draft the publication policy requires (#20636).
    pub publish_mode: homeboy_core::defaults::AgentTaskPublishMode,
    /// Evidence from the durable promotion receipt. Finalization must not
    /// discover mutable operator policy at its target checkout.
    pub repository_integrity_evidence: Option<RepositoryIntegrityEvidence>,
}

impl AgentTaskPrFinalizationOptions {
    /// Whether the publisher itself put the head branch at `head_tip`: the
    /// Cook's durable receipt or its unfinished push names exactly that commit.
    /// Manual finalization republishes the operator's own checked-out branch.
    pub(crate) fn owns_head(&self, head_tip: &str) -> bool {
        self.manual_finalization
            || self.published_head_sha.as_deref() == Some(head_tip)
            || self.pushed.as_ref().is_some_and(|pushed| {
                pushed.commit == head_tip || pushed.replaces.as_deref() == Some(head_tip)
            })
    }
}

#[derive(Debug, Clone)]
pub enum PublicationReverificationSkip {
    OperatorEvidence(String),
    PrCi,
    /// The Cook's `pr-checks` policy. Unlike an operator's recovery it
    /// covers only a target that advanced, never a rewritten one.
    CookPolicy,
}

impl PublicationReverificationSkip {
    pub(super) fn covers(&self, target: &super::PublicationTarget) -> bool {
        !matches!(self, Self::CookPolicy) || target.ahead == Some(0)
    }

    pub(super) fn base_move(&self) -> PublicationBaseMove {
        match self {
            Self::OperatorEvidence(_) => PublicationBaseMove::SkippedWithOperatorEvidence,
            Self::PrCi | Self::CookPolicy => PublicationBaseMove::SkippedForPrCi,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskPrRef {
    pub number: u64,
    pub url: String,
    pub is_draft: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskPrResolvedBase {
    pub reference: String,
    pub sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskPrDurableGateProof {
    pub run_id: String,
    pub promotion: AgentTaskPromotionReport,
}

/// The durable run finalization reads: its stored lifecycle plus the provider
/// runtimes the run record derives on read. Serialized flat, so finalization
/// evidence names the provider and model that ran beside the lifecycle.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPrDurableRun {
    #[serde(flatten)]
    pub lifecycle: RunLifecycleRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_runtime: Vec<homeboy_core::run_lifecycle_record::ProviderRuntimeLifecycle>,
}

impl AgentTaskPrDurableRun {
    pub fn from_record(record: &crate::agent_task_lifecycle::AgentTaskRunRecord) -> Self {
        Self {
            lifecycle: record.lifecycle.clone(),
            provider_runtime: record.provider_runtime(),
        }
    }
}

/// Routing and authentication for one publication, passed by reference to its operations.
#[derive(Default)]
pub struct PublicationConnection {
    pub(super) route: Option<AgentTaskPublicationRoute>,
    pub(super) base_repo: Option<homeboy_core::git::release_download::GitHubRepo>,
    pub(super) credential: Option<homeboy_core::git::github_app::PublicationCredential>,
}

impl PublicationConnection {
    pub(super) fn push_remote(&self) -> &str {
        self.route
            .as_ref()
            .map_or("origin", |route| route.push_remote.as_str())
    }

    pub(super) fn own_remote_ref(&self, head: Option<&str>) -> Option<String> {
        head.map(|head| format!("refs/remotes/{}/{head}", self.push_remote()))
    }

    pub(super) fn pr_head(&self, head: &str) -> String {
        self.route
            .as_ref()
            .map_or_else(|| head.to_string(), |route| route.pr_head(head))
    }

    pub(super) fn token(&self) -> Option<&str> {
        self.credential
            .as_ref()
            .map(|credential| credential.token())
    }
}

#[derive(Default)]
pub struct PublicationPrText {
    pub title: Option<String>,
    pub body: Option<String>,
}

pub trait AgentTaskPrFinalizationBackend {
    fn publication_connection(
        &mut self,
        _path: &str,
        _authenticate: bool,
    ) -> Result<PublicationConnection> {
        Ok(PublicationConnection::default())
    }
    fn read_publication_target_and_pr(
        &mut self,
        connection: &PublicationConnection,
        options: &AgentTaskPrFinalizationOptions,
        head: &str,
        verified_base: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> super::target::PublicationReads {
        let pr = self.find_open_pr(
            connection,
            options.component_id.as_deref(),
            &options.path,
            &options.base,
            head,
        );
        let target = super::target::observe_publication_target(
            self,
            connection,
            options,
            head,
            verified_base,
            candidate,
            || pr.as_ref().is_ok_and(Option::is_some),
        );
        (pr, target)
    }
    fn hydrate_run_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<AgentTaskPrDurableRun>;
    fn hydrate_gate_proof_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<AgentTaskPrDurableGateProof>;
    fn hydrate_optional_gate_proof_in_store(
        &mut self,
        _lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        _run_id: &str,
    ) -> Result<Option<AgentTaskPrDurableGateProof>> {
        Ok(None)
    }
    fn publication_context(
        &mut self,
        _run_id: &str,
        _lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Result<(String, Option<String>)> {
        Ok(("ambient_gh".into(), None))
    }
    /// Added paths between the verified base and candidate tree (not deletions).
    fn added_candidate_paths(
        &mut self,
        _path: &str,
        _base: &str,
        _tree: &str,
    ) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn current_branch(&mut self, path: &str) -> Result<String>;
    fn prepare_manual_candidate(
        &mut self,
        path: &str,
        base: &str,
    ) -> Result<(crate::agent_task::AgentTaskCandidate, Vec<String>)>;
    fn candidate_dates(&mut self, path: &str, candidate_sha: &str) -> Result<(String, String)>;
    /// Commit `candidate`'s tree on `parent`, keeping what the candidate
    /// merged since `parent` as later parents (#17346). Commits already pushed
    /// to the publication branch `head` are the candidate's own (#20406).
    fn publish_tree(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
        parent: &str,
        head: Option<&str>,
        message: &str,
        dates: &(String, String),
    ) -> Result<String>;
    fn resolve_base(&mut self, _path: &str, base: &str) -> Result<AgentTaskPrResolvedBase> {
        Ok(AgentTaskPrResolvedBase {
            reference: base.to_string(),
            sha: String::new(),
        })
    }
    fn resolve_verified_base(
        &mut self,
        _path: &str,
        verified_base_sha: &str,
    ) -> Result<AgentTaskPrResolvedBase> {
        Ok(AgentTaskPrResolvedBase {
            reference: verified_base_sha.to_string(),
            sha: verified_base_sha.to_string(),
        })
    }
    /// Observes the live base without updating the immutable finalization snapshot.
    fn publication_base_sha(&mut self, _path: &str, _base: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// Observes the live tip of the publication head branch on its push
    /// remote; `None` when the branch does not exist there yet.
    fn publication_head_sha(
        &mut self,
        _connection: &PublicationConnection,
        _path: &str,
        _head: &str,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    /// Counts `(only in verified_base_sha, only in live_sha)`, where `live_sha`
    /// is the observed tip of remote `branch`. Best effort: `None` when the
    /// counts cannot be observed (#17610).
    fn publication_divergence(
        &mut self,
        _path: &str,
        _branch: &str,
        _verified_base_sha: &str,
        _live_sha: &str,
    ) -> Option<(u64, u64)> {
        None
    }
    /// Whether the commit `live_sha` already holds the change `candidate`
    /// makes to `gated_base`.
    fn publication_contains(
        &mut self,
        _path: &str,
        _gated_base: &str,
        _live_sha: &str,
        _candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> Result<bool> {
        Ok(false)
    }
    /// Reconcile the gated candidate, published as `original_commit` on
    /// `gated_base`, with the live publication `target` (#20389).
    #[allow(clippy::too_many_arguments)]
    fn reconcile_with_target(
        &mut self,
        _connection: &PublicationConnection,
        _options: &AgentTaskPrFinalizationOptions,
        target: &super::PublicationTarget,
        _candidate: &crate::agent_task::AgentTaskCandidate,
        gated_base: &str,
        _original_commit: &str,
        _promotion: Option<&AgentTaskPromotionReport>,
        _lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Result<super::TargetMove> {
        match target.moved_from(gated_base) {
            None => Ok(super::TargetMove::Unmoved),
            Some(_) => Err(homeboy_core::Error::invalid_argument(
                "publication_base",
                "publication backend cannot reconcile with the moved target",
            )),
        }
    }
    /// Validates the effective prospective identity before commit mutation.
    fn validate_publication_identity(&mut self, path: &str) -> Result<GitIdentityProof>;
    /// Pushes the verified commit SHA to the candidate branch, only while its
    /// remote tip is still `expected` (`None`: the branch does not exist).
    /// Pushes nothing when `expected` already is the commit.
    fn push_branch(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        commit_sha: &str,
        head: &str,
        expected: Option<&str>,
    ) -> Result<AgentTaskPublicationGitTracking>;
    fn find_open_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<AgentTaskPrRef>>;
    /// Existing title and body, used to preserve operator edits and issue relationships.
    fn open_pr_text(
        &mut self,
        _connection: &PublicationConnection,
        _component_id: Option<&str>,
        _path: &str,
        _number: u64,
    ) -> Result<PublicationPrText> {
        Ok(PublicationPrText::default())
    }
    #[allow(clippy::too_many_arguments)]
    fn create_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<AgentTaskPrRef>;
    fn update_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<AgentTaskPrRef>;
    /// Mark a draft PR ready for review. Finalization calls this only after it
    /// observed the PR head at the pushed candidate commit (#20636).
    fn mark_pr_ready(
        &mut self,
        _connection: &PublicationConnection,
        _component_id: Option<&str>,
        _path: &str,
        _number: u64,
    ) -> Result<()> {
        Err(homeboy_core::Error::invalid_argument(
            "publish_mode",
            "publication backend cannot mark a pull request ready",
        ))
    }
    fn verify_publication_binding(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        remote_sha: &str,
        candidate_sha: &str,
        changed_files: &[String],
        pr: &AgentTaskPrRef,
    ) -> Result<AgentTaskPublicationBinding>;
}
