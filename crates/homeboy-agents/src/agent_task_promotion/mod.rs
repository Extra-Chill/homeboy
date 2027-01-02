//! Agent-task promotion: validate a succeeded outcome's patch artifact and
//! promote it into a native managed worktree, capturing
//! deterministic verification gate evidence.
//!
//! Split into focused submodules:
//! - [`types`]: promotion report data structures, status, and schema consts.
//! - [`promote`]: the promotion entrypoint and report assembly.
//! - [`committed_changes`]: committed-change discovery and evidence.
//! - [`patch`]: patch normalization and validation.
//! - [`apply`]: native workspace mutation and the serialized Lab adapter.

mod apply;
mod candidate_ref;
pub(crate) mod destination;
pub(crate) use candidate_ref::pin_applied_candidate;
pub(crate) mod candidate_bundle;
pub use candidate_bundle::{
    fetch_candidate_bundle, materialize_candidate_tree, verify_candidate_ref, CandidateBundleError,
    CANDIDATE_BUNDLE_ARTIFACT_KIND,
};
mod committed_changes;
pub(crate) mod local_delivery;
pub(crate) use committed_changes::resolve_candidate_revision;
mod fingerprint;
mod promote;
pub(crate) use promote::promotion_accepts_outcome_status;
pub(crate) mod residue;
pub(crate) use residue::restore_unpublished_cook_destination;
mod run_plan_projection;
mod types;

pub use apply::{apply_materialized_workspace_patch, preflight_managed_workspace};
pub use destination::cook_can_be_succeeded;
pub(crate) use fingerprint::committed_candidate;
pub use fingerprint::{
    candidate_fingerprint, candidate_identity_differences, AgentTaskCandidateFingerprint,
    AgentTaskPromotionCandidate, CandidateIdentityDifference,
};
#[cfg(test)]
pub(crate) use promote::TEST_DECLARED_BASE_RETRY_WINDOW_MS_ENV;
pub(crate) use promote::{
    active_gate_supervision, verify_publication_candidate, with_gate_supervision,
};
pub(crate) use promote::{
    capture_declared_base, materialize_declared_base_sha, verify_declared_base_on_origin,
};
pub(crate) use promote::{emit_promotion_progress, emit_promotion_progress_with_output};
pub(crate) use promote::{gate_setup_outcome_failure, promotion_gate_commands};
pub use promote::{
    promote, promote_with_checkpoint, promotion_is_resumable, resume_promoted_patch,
    with_promotion_progress, PromotionProgress, PromotionProgressCallback,
};
pub(crate) use promote::{
    promote_with_checkpoint_in_observation_store, resume_promoted_patch_in_observation_store,
    resume_promoted_patch_replacement_gates_in_observation_store, validate_candidate_commit,
};
pub use run_plan_projection::mirror_agent_task_run_plan_aggregate;
pub use types::{
    AgentTaskPromotionCommandCapture, AgentTaskPromotionCommandReport,
    AgentTaskPromotionNotification, AgentTaskPromotionReport, AgentTaskPromotionRequest,
    AgentTaskPromotionSource, AgentTaskPromotionStatus, AgentTaskPromotionTarget,
    AgentTaskPromotionVerifiedBase, GateFeedbackBaseline, AGENT_TASK_PROMOTION_REPORT_SCHEMA,
};

#[cfg(test)]
pub(crate) mod tests;
