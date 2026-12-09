//! The one observation of where a candidate publishes: which ref, its live
//! tip, and how far that tip moved from the gated base.

use homeboy_core::error::Result;

use super::{AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions};

/// Which ref a candidate publishes onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicationTargetKind {
    /// The PR's base branch: a fresh head, or one this Cook published itself.
    BaseBranch,
    /// An existing PR head the candidate was cooked on: publication stacks
    /// onto it, so only a move of the head itself moves the target.
    PrHead,
}

/// Where a candidate publishes, observed live just before publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublicationTarget {
    pub(crate) kind: PublicationTargetKind,
    pub(crate) branch: String,
    /// The target ref's live tip; `None` when it could not be observed.
    pub(crate) live_sha: Option<String>,
    /// Commits the live tip holds beyond the gated base, when observable.
    pub(crate) behind_by: Option<u64>,
}

/// Observe the publication target for `head`, gated on `verified_base`.
///
/// A candidate cooked on an existing PR head has the head's tip as its gated
/// base. While the live head still sits on that base, publication is a
/// fast-forward however far the PR's base branch moved (#20338). When the head
/// grew on top of it, the target is the moved head, never the base branch: a
/// moved PR reconciled against `main` would be flattened onto it (#20361). A
/// head whose gated base is already on the base branch is this Cook's own
/// earlier publication, so its target is the base branch.
pub(crate) fn observe_publication_target<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    options: &AgentTaskPrFinalizationOptions,
    head: &str,
    verified_base: &str,
) -> Result<PublicationTarget> {
    let path = options.path.as_str();
    let mut observed_base_tip = None;
    if !verified_base.is_empty() {
        if let Some(head_tip) = backend.publication_head_sha(path, head)? {
            let pr_head = |behind_by| PublicationTarget {
                kind: PublicationTargetKind::PrHead,
                branch: head.to_string(),
                live_sha: Some(head_tip.clone()),
                behind_by: Some(behind_by),
            };
            if head_tip == verified_base {
                return Ok(pr_head(0));
            }
            if let Some((0, behind_by)) =
                backend.publication_divergence(path, head, verified_base, &head_tip)
            {
                let base_tip = backend.publication_base_sha(path, &options.base)?;
                let on_base_branch = base_tip.as_deref().is_some_and(|tip| {
                    backend
                        .publication_divergence(path, &options.base, verified_base, tip)
                        .is_some_and(|(ahead, _)| ahead == 0)
                });
                if !on_base_branch {
                    return Ok(pr_head(behind_by));
                }
                observed_base_tip = Some(base_tip);
            }
        }
    }
    let live_sha = match observed_base_tip {
        Some(tip) => tip,
        None => backend.publication_base_sha(path, &options.base)?,
    };
    let behind_by = match live_sha.as_deref() {
        Some(live) if live == verified_base => Some(0),
        Some(live) if !verified_base.is_empty() => backend
            .publication_divergence(path, &options.base, verified_base, live)
            .map(|(_, behind)| behind),
        _ => None,
    };
    Ok(PublicationTarget {
        kind: PublicationTargetKind::BaseBranch,
        branch: options.base.clone(),
        live_sha,
        behind_by,
    })
}
