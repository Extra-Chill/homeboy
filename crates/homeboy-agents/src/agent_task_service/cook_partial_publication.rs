//! Explicit publication of an agent-declared partial Cook candidate.

use super::*;
use agent_task_lifecycle::{InfrastructureWaiver, OperatorAcceptance, WaivedGate};

/// Prepare the explicit scope and its receipt before invoking the shared publisher.
#[allow(
    clippy::too_many_arguments,
    reason = "explicit scope and publication dependencies"
)]
pub(super) fn prepare_publication_scope(
    id: &str,
    recipe: &super::super::AgentTaskCookRecipe,
    request: &super::super::CookPublishRequest,
    preflight: bool,
    scope: RecoveryScope<'_>,
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    proof: &super::super::CandidateProof,
    publish: &mut impl FnMut(bool, Option<&RecoveryPublicationReceipt>) -> Result<Value>,
) -> Result<Value> {
    let field = if request.partial {
        "publish-partial"
    } else {
        "evidence"
    };
    let invalid = |message: &str| Error::validation_invalid_argument(field, message, None, None);
    if request.review_form.is_some() || !request.review_overrides.is_empty() {
        return Err(invalid(
            "explicit publication scope cannot be combined with review form replacements",
        ));
    }
    let aggregate = store.read_aggregate(id)?;
    let form = super::super::cook::review_form_from_aggregate(&aggregate)?
        .ok_or_else(|| invalid("a recorded review form is required"))?;
    form.validate(title_policy_for_recipe(recipe, id))?;
    let infrastructure_waiver =
        proof.gates == super::super::CandidateGateProof::InfrastructureWaiver;
    let reason = match form.incomplete_reason() {
        Some(reason) => reason,
        None if infrastructure_waiver => "",
        None => {
            return Err(invalid(
                "the agent must declare incomplete with remaining scope",
            ))
        }
    };
    let record = store.read_record(id)?;
    if let RecoveryScope::OperatorAccepted(evidence) = scope {
        if proof.scope == super::super::CandidateScope::Partial {
            return Err(invalid(
                "an already partially published candidate cannot be attested as complete",
            ));
        }
        let recorded = record.candidate_acceptance().operator_acceptance.as_ref();
        let waiver = infrastructure_waiver.then(|| {
            let gate_ids = proof
                .promotion
                .finalization_blocking_gates()
                .map(|gate| gate.id.clone())
                .collect::<Vec<_>>();
            InfrastructureWaiver {
                infrastructure_gates: gate_ids
                    .iter()
                    .map(|id| WaivedGate {
                        id: id.clone(),
                        classification: "environment".to_string(),
                    })
                    .collect(),
                gate_ids,
                candidate_sha: proof
                    .promotion
                    .candidate
                    .as_ref()
                    .map(|candidate| candidate.candidate_sha.clone()),
                operator: recorded
                    .and_then(|recorded| recorded.waiver.as_ref())
                    .map(|waiver| waiver.operator.clone())
                    .unwrap_or_else(super::super::cook_recovery::local_operator),
                reason: evidence.to_string(),
            }
        });
        let acceptance = OperatorAcceptance {
            evidence: evidence.to_string(),
            remaining_scope: reason.to_string(),
            promotion: json!(proof.promotion),
            waiver,
        };
        if recorded.is_some_and(|recorded| recorded != &acceptance) {
            return Err(invalid(
                "durable metadata already contains a different operator acceptance",
            ));
        }
        let receipt = RecoveryPublicationReceipt::OperatorAcceptance(acceptance);
        let value = publish(preflight, Some(&receipt))?;
        return Ok(if preflight && value["status"] == "validated" {
            json!({"status": "validated", "operator_verified": true, "evidence": evidence})
        } else {
            value
        });
    }
    let RecoveryScope::Partial(tracker) = scope else {
        unreachable!("recorded scope does not prepare a new receipt");
    };
    // Partial publication preserves the agent's incomplete verdict.
    let source = recipe
        .source_refs
        .iter()
        .find(|url| crate::agent_task_notify::tracker::github_issue_ref(url).is_some())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "publish-partial",
                "a GitHub issue task tracker is required",
                None,
                None,
            )
        })?;
    if matches!(
        proof.scope,
        super::super::CandidateScope::OperatorAccepted { .. }
    ) {
        return Err(Error::validation_invalid_argument(
            "publish-partial",
            "candidate already has an operator acceptance receipt",
            None,
            None,
        ));
    }
    // The source issue tracks the remaining scope: it stays open and receives
    // the scope as a comment, which the next Cook on that issue reads. A second
    // issue per partial delivery only split one task across two open issues.
    let recorded = record.cook_delivery().partial_delivery.as_ref();
    // A recorded receipt is replayed as stored: older ones also carry the
    // follow-up issue they created.
    let receipt = RecoveryPublicationReceipt::Partial(recorded.cloned().unwrap_or_else(|| {
        super::super::PartialDelivery {
            remaining_scope: reason.to_string(),
            source: source.clone(),
            follow_up_url: None,
        }
    }));
    if preflight || recorded.is_none() {
        let value = publish(true, Some(&receipt))?;
        if value["status"] != "validated" {
            return Ok(value);
        }
        if preflight {
            return Ok(json!({"status": "validated", "remaining_scope": reason, "source": source}));
        }
    }
    let marker = format!("<!-- homeboy-partial:{id} -->");
    let value = publish(false, Some(&receipt))?;
    let pr_url = value["pr_url"].as_str().ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "publication did not return a PR URL; the remaining scope was not posted",
            None,
            None,
        )
    })?;
    // Query the remote marker on every retry, including after a lost
    // addComment response. Local checkpoints alone cannot close that gap.
    let found = tracker(&["issue", "view", source, "--json", "comments"])?;
    let found: Value =
        serde_json::from_str(&found).map_err(|e| Error::internal_json(e.to_string(), None))?;
    let exists = found["comments"].as_array().is_some_and(|comments| {
        comments.iter().any(|comment| {
            comment["body"]
                .as_str()
                .is_some_and(|body| body.contains(&marker))
        })
    });
    if !exists {
        let comment = partial_comment(&marker, pr_url, reason);
        tracker(&["issue", "comment", source, "--body", &comment])?;
    }
    Ok(value)
}

fn partial_comment(marker: &str, pr: &str, reason: &str) -> String {
    // Leave ample room below GitHub's 65,536-character comment limit even
    // when an agent supplies an exceptionally large incomplete_reason.
    let scope: String = reason.chars().take(8_000).collect();
    let suffix = if scope.len() < reason.len() {
        "\n\nRemaining scope truncated here; see the pull request for the full scope."
    } else {
        ""
    };
    format!(
        "{marker}\n\nPartly delivered by {pr}. This issue tracks what is left.\n\nRemaining scope:\n{scope}{suffix}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_bounds_large_agent_scope() {
        let body = partial_comment("<!-- marker -->", "pr", &"😀".repeat(100_000));
        assert!(body.len() < 65_536);
        assert!(body.contains("Remaining scope truncated"));
        assert!(body.contains("Partly delivered by pr."));
    }
}

pub(in crate::agent_task_service) fn partial_tracker_command(args: &[&str]) -> Result<String> {
    let client = homeboy_core::git::GhClient::for_url(args[2])?;
    let output = client
        .output(args)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    if !output.status.success() {
        return Err(Error::validation_invalid_argument(
            "tracker",
            String::from_utf8_lossy(&output.stderr).to_string(),
            None,
            None,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}
