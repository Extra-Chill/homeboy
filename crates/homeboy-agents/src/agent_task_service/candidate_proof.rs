//! The one derived answer to "may this candidate publish?" (#19807).
//!
//! Every publish entry (Cook finalize, recover Publish, operator acceptance
//! and partial publication) asks [`candidate_gate_proof`] or
//! [`candidate_proof`], so they cannot disagree about which gates prove a
//! candidate or how an unproven candidate is refused. The proof is a pure
//! projection over durable facts; it stores nothing.

use homeboy_core::Error;
use serde_json::Value;

use crate::agent_task_lifecycle;
use crate::agent_task_promotion::{AgentTaskPromotionReport, AgentTaskPromotionStatus};

/// Authorization a regate records when it re-runs the declared gates.
pub(crate) const REGATE_DECLARED_AUTHORIZATION: &str =
    "recover regate recorded deterministic gates";
/// Authorization prefix a regate records when operator commands replace them.
pub(crate) const REGATE_REPLACED_AUTHORIZATION: &str =
    "recover --regate replaced the declared verify commands with";

/// Which gates prove the candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateGateProof {
    /// The candidate's declared gates, from its promotion or a regate of them.
    Declared,
    /// Operator-supplied gates run by `recover --regate --verify`.
    Replaced { authorization: String },
    /// An externally produced, operator-authorized promotion report.
    External { authorization: String },
}

/// What the candidate delivers, from its review form and publication receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateScope {
    Complete,
    Incomplete { remaining: String },
    OperatorAccepted { evidence: String },
    Partial,
}

#[derive(Debug, Clone)]
pub struct CandidateProof {
    pub gates: CandidateGateProof,
    pub scope: CandidateScope,
    pub promotion: AgentTaskPromotionReport,
}

/// Why a candidate may not publish. Converts into the single refusal every
/// publish entry returns.
#[derive(Debug)]
pub enum CandidateProofRefusal {
    /// The attempt has no persisted applied candidate.
    NoCandidate { run_id: String },
    /// The candidate's gates are not finalization-eligible.
    UnprovenGates {
        run_id: String,
        blocking_gate: Option<String>,
    },
    /// Durable state could not be read.
    Store(Error),
}

impl From<Error> for CandidateProofRefusal {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl From<CandidateProofRefusal> for Error {
    fn from(refusal: CandidateProofRefusal) -> Self {
        match refusal {
            CandidateProofRefusal::NoCandidate { run_id } => Error::validation_invalid_argument(
                "cook_delivery.artifacts.promotion",
                "publication requires the attempt's persisted applied promotion",
                Some(run_id),
                None,
            ),
            CandidateProofRefusal::UnprovenGates {
                run_id,
                blocking_gate,
            } => {
                let regate = super::regate_recovery_command(&run_id);
                let status = format!(
                    "homeboy agent-task status {}",
                    homeboy_core::error::posix_quote_arg(&run_id)
                );
                let gate = blocking_gate
                    .map(|gate| format!(" (blocking gate `{gate}`)"))
                    .unwrap_or_default();
                Error::validation_invalid_argument(
                    "cook_delivery.artifacts.promotion.status",
                    format!(
                        "candidate gates are not finalization-eligible{gate}; inspect them with `{status}`, then re-verify the candidate: `{regate}`"
                    ),
                    Some(run_id),
                    Some(vec![regate, status]),
                )
            }
            CandidateProofRefusal::Store(error) => error,
        }
    }
}

/// The single gate-eligibility decision for publication. A proven inherited
/// (baseline-red) failure passes, as [`AgentTaskPromotionReport::finalization_eligible`]
/// defines.
pub(crate) fn candidate_gate_proof(
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<CandidateGateProof, CandidateProofRefusal> {
    if !promotion.finalization_eligible() {
        return Err(CandidateProofRefusal::UnprovenGates {
            run_id: run_id.to_string(),
            blocking_gate: promotion
                .finalization_blocking_gates()
                .next()
                .map(|gate| gate.id.clone()),
        });
    }
    let authorization = promotion
        .provenance
        .pointer("/replacement_gate_proof/operator_authorization")
        .and_then(Value::as_str);
    Ok(match authorization {
        None => CandidateGateProof::Declared,
        Some(text) if text.starts_with(REGATE_DECLARED_AUTHORIZATION) => {
            CandidateGateProof::Declared
        }
        Some(text) if text.starts_with(REGATE_REPLACED_AUTHORIZATION) => {
            CandidateGateProof::Replaced {
                authorization: text.to_string(),
            }
        }
        Some(text) => CandidateGateProof::External {
            authorization: text.to_string(),
        },
    })
}

/// Derive the publication proof of an attempt's persisted candidate.
pub fn candidate_proof(run_id: &str) -> Result<CandidateProof, CandidateProofRefusal> {
    let no_candidate = || CandidateProofRefusal::NoCandidate {
        run_id: run_id.to_string(),
    };
    let promotion =
        super::cook_promotion::persisted_promotion_for_attempt(run_id)?.ok_or_else(no_candidate)?;
    let gates = candidate_gate_proof(run_id, &promotion)?;
    // Recovery never re-runs gates, so it reads the status the same rule
    // normalizes: an applied candidate, or a verified one that changed files.
    let status = promotion.gate_outcome().status;
    if !(status == AgentTaskPromotionStatus::Applied
        || (status == AgentTaskPromotionStatus::VerifiedNoChanges
            && !promotion.changed_files.is_empty()))
    {
        return Err(no_candidate());
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let metadata = store.read_record(run_id)?.metadata;
    let scope = if let Some(acceptance) = metadata.get("operator_acceptance") {
        CandidateScope::OperatorAccepted {
            evidence: acceptance["evidence"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }
    } else if metadata.get("partial_delivery").is_some() {
        CandidateScope::Partial
    } else {
        store
            .read_aggregate(run_id)
            .ok()
            .and_then(|aggregate| super::cook::review_form_from_aggregate(&aggregate).ok())
            .flatten()
            .and_then(|form| form.incomplete_reason().map(str::to_string))
            .map_or(CandidateScope::Complete, |remaining| {
                CandidateScope::Incomplete { remaining }
            })
    };
    Ok(CandidateProof {
        gates,
        scope,
        promotion,
    })
}
