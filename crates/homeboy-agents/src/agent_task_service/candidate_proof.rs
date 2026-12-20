//! The one derived answer to "may this candidate publish?" (#19807).
//!
//! Cook publication derives this proof before building a PR. The proof is a
//! projection over the promotion and durable scope receipts; it stores nothing.

use homeboy_core::Error;
use serde_json::Value;

use crate::agent_task_lifecycle;
use crate::agent_task_promotion::{AgentTaskPromotionReport, AgentTaskPromotionStatus};

/// Durable discriminator for a recorded replacement gate proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementGateProofKind {
    Declared,
    Replaced,
    External,
}

/// Which gates prove the candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateGateProof {
    /// The candidate's declared gates, from its promotion or a regate of them.
    Declared,
    /// Operator-supplied gates run by `recover --regate --verify`.
    Replaced { authorization: String },
    /// An externally produced, operator-authorized promotion report.
    External { authorization: String },
    /// Draft publication with explicit evidence, without treating failed gates as passed.
    InfrastructureWaiver,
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
        baseline_red: bool,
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
                baseline_red,
            } => {
                let (regate, alternative) = if baseline_red {
                    (
                        Some(super::baseline_red_regate_command(&run_id)),
                        format!(
                            "homeboy agent-task recover {} --regate --reason '<TEXT>'",
                            homeboy_core::error::posix_quote_arg(&run_id)
                        ),
                    )
                } else {
                    super::CookRecoveryStep::candidate_regate_actions(&run_id)
                };
                let mut suggestions: Vec<_> = regate
                    .into_iter()
                    .chain(std::iter::once(alternative))
                    .collect();
                let guidance = suggestions
                    .iter()
                    .map(|command| format!("`{command}`"))
                    .collect::<Vec<_>>()
                    .join(" or ");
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
                        "candidate gates are not finalization-eligible{gate}; inspect them with `{status}`, then re-verify the candidate with {guidance}"
                    ),
                    Some(run_id),
                    {
                        suggestions.push(status);
                        Some(suggestions)
                    },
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
            baseline_red: promotion.baseline_red_gates().next().is_some(),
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
    let kind = promotion.provenance.pointer("/replacement_gate_proof/kind");
    classify_gate_proof(run_id, kind, authorization).map_err(Into::into)
}

fn classify_gate_proof(
    run_id: &str,
    kind: Option<&Value>,
    authorization: Option<&str>,
) -> homeboy_core::Result<CandidateGateProof> {
    let invalid = |message| {
        Error::validation_invalid_argument(
            "replacement_gate_proof",
            message,
            Some(run_id.into()),
            None,
        )
    };
    let kind = match kind {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| invalid("unrecognized replacement gate proof kind"))?,
        None if authorization.is_some() => ReplacementGateProofKind::External,
        None => ReplacementGateProofKind::Declared,
    };
    let authorization = || {
        authorization
            .map(str::to_string)
            .ok_or_else(|| invalid("replacement gate proof is missing its operator authorization"))
    };
    Ok(match kind {
        ReplacementGateProofKind::Declared => CandidateGateProof::Declared,
        ReplacementGateProofKind::Replaced => CandidateGateProof::Replaced {
            authorization: authorization()?,
        },
        ReplacementGateProofKind::External => CandidateGateProof::External {
            authorization: authorization()?,
        },
    })
}

/// Derive the publication proof of an attempt's persisted candidate.
pub fn candidate_proof(run_id: &str) -> Result<CandidateProof, CandidateProofRefusal> {
    candidate_proof_in_store(
        run_id,
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        None,
    )
}

pub(super) fn candidate_proof_in_store(
    run_id: &str,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    current_promotion: Option<&AgentTaskPromotionReport>,
) -> Result<CandidateProof, CandidateProofRefusal> {
    derive_candidate_proof(run_id, store, current_promotion, false)
}

pub(super) fn recovery_candidate_proof(
    run_id: &str,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    operator_evidence: bool,
) -> Result<CandidateProof, CandidateProofRefusal> {
    derive_candidate_proof(run_id, store, None, operator_evidence)
}

fn derive_candidate_proof(
    run_id: &str,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    current_promotion: Option<&AgentTaskPromotionReport>,
    operator_evidence: bool,
) -> Result<CandidateProof, CandidateProofRefusal> {
    let no_candidate = || CandidateProofRefusal::NoCandidate {
        run_id: run_id.to_string(),
    };
    let recovering = current_promotion.is_none();
    let promotion = match current_promotion {
        Some(promotion) => promotion.clone(),
        None => super::cook_promotion::persisted_promotion_for_attempt_in_store(store, run_id)?
            .ok_or_else(no_candidate)?,
    };
    let gates = if operator_evidence
        && promotion.infrastructure_only_blocking_gates()
        && promotion.status.applied_without_passing_verdict()
        && promotion.candidate.is_some()
        && !promotion.changed_files.is_empty()
    {
        CandidateGateProof::InfrastructureWaiver
    } else {
        candidate_gate_proof(run_id, &promotion)?
    };
    // Recovery never re-runs gates, so it reads the status the same rule
    // normalizes: an applied candidate, or a verified one that changed files.
    let status = promotion.gate_outcome().status;
    if recovering
        && gates != CandidateGateProof::InfrastructureWaiver
        && !(status == AgentTaskPromotionStatus::Applied
            || (status == AgentTaskPromotionStatus::VerifiedNoChanges
                && !promotion.changed_files.is_empty()))
    {
        return Err(no_candidate());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replacement_gate_proof_kind_does_not_depend_on_authorization_text() {
        let text = "recover --regate replaced the declared verify commands with: `true`";
        let external = CandidateGateProof::External {
            authorization: text.into(),
        };
        for (kind, authorization, expected) in [
            (
                Some(json!("declared")),
                Some(text),
                CandidateGateProof::Declared,
            ),
            (
                Some(json!("replaced")),
                Some(text),
                CandidateGateProof::Replaced {
                    authorization: text.into(),
                },
            ),
            (Some(json!("external")), Some(text), external.clone()),
            (None, Some(text), external),
            (None, None, CandidateGateProof::Declared),
        ] {
            assert_eq!(
                classify_gate_proof("run", kind.as_ref(), authorization).unwrap(),
                expected
            );
        }
    }
}
