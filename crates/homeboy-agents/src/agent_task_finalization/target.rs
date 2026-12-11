//! The one observation of where a candidate publishes: which ref, its live
//! tip, and how far that tip moved from the gated base.

use homeboy_core::error::{Error, Result};

use crate::agent_task_service::CookDeliveryBlockerCode;

use super::{AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions};

/// Which ref a candidate publishes onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationTargetKind {
    /// The PR's base branch: a fresh head, or one this Cook published itself.
    BaseBranch,
    /// An existing PR head the candidate was cooked on: publication stacks
    /// onto it, so only a move of the head itself moves the target.
    PrHead,
}

/// Where a candidate publishes, observed live just before publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationTarget {
    pub(crate) kind: PublicationTargetKind,
    pub(crate) branch: String,
    /// The target ref's live tip; `None` when it could not be observed.
    pub(crate) live_sha: Option<String>,
    /// Commits the live tip holds beyond the gated base, when observable.
    pub(crate) behind_by: Option<u64>,
    /// Commits of the gated base the live tip no longer holds, when
    /// observable: nonzero when the target was rewritten, so its move is not
    /// a delta on top of what was gated.
    pub(crate) ahead: Option<u64>,
}

impl PublicationTarget {
    /// The live tip when it moved away from `gated_base`; `None` when the
    /// target still sits on the gated base or could not be observed.
    pub(crate) fn moved_from(&self, gated_base: &str) -> Option<&str> {
        self.live_sha.as_deref().filter(|live| *live != gated_base)
    }
}

/// Observe the publication target for `head`, gated on `verified_base`.
///
/// A candidate cooked on an existing PR head has the head's tip as its gated
/// base. While the live head still sits on that base, publication is a
/// fast-forward however far the PR's base branch moved (#20338). A head whose
/// live tip is the commit this Cook recorded publishing
/// (`options.published_head_sha`), or a manual finalization's checked-out
/// branch, is the publisher's own, so its target is the base branch. Any other head that grew on top of the gated base is the target,
/// never the base branch: a moved PR reconciled against `main` would be
/// flattened onto it (#20361). A head that cannot be measured from the gated
/// base refuses publication rather than falling back to the base branch.
pub(crate) fn observe_publication_target<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    options: &AgentTaskPrFinalizationOptions,
    head: &str,
    verified_base: &str,
) -> Result<PublicationTarget> {
    let path = options.path.as_str();
    if !verified_base.is_empty() {
        if let Some(head_tip) = backend.publication_head_sha(path, head)? {
            let pr_head = |behind_by| PublicationTarget {
                kind: PublicationTargetKind::PrHead,
                branch: head.to_string(),
                live_sha: Some(head_tip.clone()),
                behind_by: Some(behind_by),
                ahead: Some(0),
            };
            if head_tip == verified_base {
                return Ok(pr_head(0));
            }
            // Manual finalization republishes the operator's own checked-out
            // branch, so its head is never someone else's PR head.
            let own_head = options.manual_finalization
                || options.published_head_sha.as_deref() == Some(head_tip.as_str());
            if !own_head {
                return match backend.publication_divergence(path, head, verified_base, &head_tip) {
                    Some((0, behind_by)) => Ok(pr_head(behind_by)),
                    Some(_) => Err(rewritten_head(head, verified_base, &head_tip)),
                    None => Err(unobservable_head(head, verified_base, &head_tip)),
                };
            }
        }
    }
    let live_sha = backend.publication_base_sha(path, &options.base)?;
    let divergence = match live_sha.as_deref() {
        Some(live) if live == verified_base => Some((0, 0)),
        Some(live) if !verified_base.is_empty() => {
            backend.publication_divergence(path, &options.base, verified_base, live)
        }
        _ => None,
    };
    Ok(PublicationTarget {
        kind: PublicationTargetKind::BaseBranch,
        branch: options.base.clone(),
        live_sha,
        behind_by: divergence.map(|(_, behind)| behind),
        ahead: divergence.map(|(ahead, _)| ahead),
    })
}

/// The PR head no longer contains the gated base: it was force-pushed, so
/// neither stacking onto it nor the base branch publishes what was verified.
fn rewritten_head(head: &str, verified_base: &str, head_tip: &str) -> Error {
    let mut error = Error::validation_invalid_argument(
        "head",
        format!(
            "publication target `{head}` was rewritten: its live tip {head_tip} no longer contains the gated base {verified_base}; publication refused"
        ),
        Some(head.to_string()),
        None,
    );
    error.details["publication_target"] = serde_json::json!({
        "branch": head, "live_sha": head_tip, "verified_base_sha": verified_base,
    });
    CookDeliveryBlockerCode::PublishRefused.mark(error)
}

/// The PR head moved but its distance from the gated base could not be
/// measured (fetch failure or unknown object): retry once it is observable.
fn unobservable_head(head: &str, verified_base: &str, head_tip: &str) -> Error {
    let mut error = Error::git_command_failed(format!(
        "could not observe publication target `{head}` (live tip {head_tip}) from the gated base {verified_base}; publication refused until the target is observable"
    ));
    error.details["publication_target"] = serde_json::json!({
        "branch": head, "live_sha": head_tip, "verified_base_sha": verified_base,
    });
    error.retryable = Some(true);
    CookDeliveryBlockerCode::Environment.mark(error)
}
