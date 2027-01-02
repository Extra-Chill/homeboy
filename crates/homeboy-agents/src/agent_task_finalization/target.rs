//! The one observation of where a candidate publishes: which ref, its live
//! tip, and how far that tip moved from the gated base.

use homeboy_core::error::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::agent_task_service::CookDeliveryBlockerCode;

use super::{
    AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions, AgentTaskPrRef,
    PublicationConnection, PublicationPush,
};

pub type PublicationReads = (Result<Option<AgentTaskPrRef>>, Result<ObservedPublication>);
use crate::agent_task::AgentTaskCandidate;

/// Which ref a candidate publishes onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationTargetKind {
    /// The PR's base branch: a fresh head, or one this Cook published itself.
    BaseBranch,
    /// An existing PR head the candidate was cooked on: publication stacks
    /// onto it, so only a move of the head itself moves the target.
    PrHead,
}

/// Where a candidate publishes, observed live just before publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// The publication target with the state of the head branch it was read from.
pub struct ObservedPublication {
    pub(crate) target: PublicationTarget,
    /// The head branch's live tip: the only tip the push may replace.
    pub(crate) head_sha: Option<String>,
    /// The live tip is a commit this Cook published.
    pub(crate) own_head: bool,
    /// The push that already put this candidate on the head branch. Its
    /// publication continues at the pull request, on that push's target.
    pub(crate) landed: Option<PublicationPush>,
}

/// Observe the publication target for `head`, gated on `verified_base`.
///
/// A candidate cooked on an existing PR head has the head's tip as its gated
/// base. While the live head still sits on that base, publication is a
/// fast-forward however far the PR's base branch moved (#20338). A head whose
/// live tip this Cook published (see
/// [`AgentTaskPrFinalizationOptions::owns_head`]) targets the base branch. Any
/// other head is someone else's: publication stacks onto it only as the head of
/// an open PR (`open_pr`) this Cook has no unfinished push to, never flattening
/// it onto the base branch (#20361), and otherwise refuses (#21251). A head
/// that cannot be measured from the gated base refuses too.
pub(crate) fn observe_publication_target<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    connection: &PublicationConnection,
    options: &AgentTaskPrFinalizationOptions,
    head: &str,
    verified_base: &str,
    candidate: &AgentTaskCandidate,
    open_pr: impl FnOnce() -> bool,
) -> Result<ObservedPublication> {
    let path = options.path.as_str();
    let head_sha = backend.publication_head_sha(connection, path, head)?;
    let own_head = head_sha
        .as_deref()
        .is_some_and(|head_tip| options.owns_head(head_tip));
    let observed = |target| ObservedPublication {
        target,
        head_sha: head_sha.clone(),
        own_head,
        landed: None,
    };
    let mut foreign_head = None;
    if let Some(head_tip) = head_sha.as_deref().filter(|_| !verified_base.is_empty()) {
        let pr_head = |behind_by| PublicationTarget {
            kind: PublicationTargetKind::PrHead,
            branch: head.to_string(),
            live_sha: Some(head_tip.to_string()),
            behind_by: Some(behind_by),
            ahead: Some(0),
        };
        if head_tip == verified_base {
            return Ok(observed(pr_head(0)));
        }
        if !own_head {
            match backend.publication_divergence(path, head, verified_base, head_tip) {
                // A pull request that already holds the candidate settles it.
                Some((0, behind_by))
                    if open_pr()
                        && (options.pushed.is_none()
                            || backend.publication_contains(
                                path,
                                verified_base,
                                head_tip,
                                candidate,
                            )?) =>
                {
                    return Ok(observed(pr_head(behind_by)))
                }
                Some((0, _)) => foreign_head = Some(head_tip),
                Some(_) => return Err(rewritten_head(head, verified_base, head_tip)),
                None => return Err(unobservable_head(head, verified_base, head_tip)),
            }
        }
    }
    let live_sha = backend.publication_base_sha(path, &options.base)?;
    let landed = options.pushed.as_ref().filter(|pushed| {
        options.reverification.is_none()
            && head_sha.as_deref() == Some(pushed.commit.as_str())
            && pushed.candidate_sha == candidate.candidate_sha
            && pushed.verified_base_sha == verified_base
    });
    if foreign_head.is_some() || landed.is_some() {
        // A base branch that holds the candidate settles it, whoever moved it.
        let contained = match live_sha.as_deref().filter(|live| *live != verified_base) {
            Some(live) => backend.publication_contains(path, verified_base, live, candidate)?,
            None => false,
        };
        if !contained {
            if let Some(head_tip) = foreign_head {
                return Err(unowned_head(head, verified_base, head_tip));
            }
            if let Some(landed) = landed {
                return Ok(ObservedPublication {
                    landed: Some(landed.clone()),
                    ..observed(landed.target.clone())
                });
            }
        }
    }
    let divergence = match live_sha.as_deref() {
        Some(live) if live == verified_base => Some((0, 0)),
        Some(live) if !verified_base.is_empty() => {
            backend.publication_divergence(path, &options.base, verified_base, live)
        }
        _ => None,
    };
    Ok(observed(PublicationTarget {
        kind: PublicationTargetKind::BaseBranch,
        branch: options.base.clone(),
        live_sha,
        behind_by: divergence.map(|(_, behind)| behind),
        ahead: divergence.map(|(ahead, _)| ahead),
    }))
}

/// The head branch holds commits this Cook has no record of pushing, and no
/// open pull request makes it a head to stack onto (#21251).
fn unowned_head(head: &str, verified_base: &str, head_tip: &str) -> Error {
    let mut error = Error::validation_invalid_argument(
        "head",
        format!(
            "publication branch `{head}` is at {head_tip}, which this Cook has no record of pushing; it was left unchanged and publication refused. Open a pull request from that branch if it holds the wanted change; otherwise move the branch aside and recover the Cook again"
        ),
        Some(head.to_string()),
        None,
    );
    error.details["publication_target"] = serde_json::json!({
        "branch": head, "live_sha": head_tip, "verified_base_sha": verified_base,
    });
    CookDeliveryBlockerCode::PublishRefused.mark(error)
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
