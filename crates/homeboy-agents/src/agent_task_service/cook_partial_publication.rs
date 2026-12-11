//! Explicit publication of an agent-declared partial Cook candidate.

use super::*;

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
        let mut receipt = RecoveryPublicationReceipt {
            key: "operator_acceptance",
            excludes: "partial_delivery",
            value: json!({
                "evidence": evidence,
                "remaining_scope": reason,
                "promotion": proof.promotion,
            }),
        };
        if infrastructure_waiver {
            let gates = proof
                .promotion
                .finalization_blocking_gates()
                .map(|gate| &gate.id)
                .collect::<Vec<_>>();
            receipt.value["gate_ids"] = json!(gates);
            receipt.value["infrastructure_gates"] = json!(gates
                .iter()
                .map(|id| json!({"id": id, "classification": "environment"}))
                .collect::<Vec<_>>());
            receipt.value["candidate_sha"] = json!(proof
                .promotion
                .candidate
                .as_ref()
                .map(|candidate| &candidate.candidate_sha));
            let previous = &record.metadata[receipt.key];
            receipt.value["operator"] = json!(previous["operator"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(super::super::cook_recovery::local_operator));
            receipt.value["reason"] = json!(evidence);
        }
        if record
            .metadata
            .get(receipt.key)
            .is_some_and(|value| value != &receipt.value)
        {
            return Err(invalid(
                "durable metadata already contains a different operator acceptance",
            ));
        }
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
    let issue = crate::agent_task_notify::tracker::github_issue_ref(source).unwrap();
    let repo = format!("{}/{}", issue.owner, issue.repo);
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
    let receipt = |url: &str| RecoveryPublicationReceipt {
        key: "partial_delivery",
        excludes: "operator_acceptance",
        value: json!({"follow_up_url": url, "remaining_scope": reason, "source": source}),
    };
    // Validate with the source URL as a stand-in before creating a follow-up.
    // The actual tracker URL is validated again as part of publication.
    if preflight || record.metadata.get("partial_delivery").is_none() {
        let value = publish(true, Some(&receipt(source)))?;
        if value["status"] != "validated" {
            return Ok(value);
        }
        if preflight {
            return Ok(json!({"status": "validated", "remaining_scope": reason, "source": source}));
        }
    }
    let marker = format!("<!-- homeboy-partial:{id} -->");
    let follow_up = if let Some(url) = record
        .metadata
        .pointer("/partial_delivery/follow_up_url")
        .and_then(Value::as_str)
    {
        url.to_string()
    } else {
        // Search the durable remote marker before creating: retry after a lost
        // create response must not file the remaining work twice.
        let found = tracker(&[
            "issue",
            "list",
            "-R",
            &repo,
            "--state",
            "all",
            "--search",
            &format!("{id} in:body"),
            "--json",
            "url,body",
        ])?;
        let entries: Vec<Value> =
            serde_json::from_str(&found).map_err(|e| Error::internal_json(e.to_string(), None))?;
        let existing = entries
            .iter()
            .find(|entry| {
                entry["body"]
                    .as_str()
                    .is_some_and(|body| body.contains(&marker))
            })
            .and_then(|entry| entry["url"].as_str());
        match existing {
            Some(url) => url.to_string(),
            None => tracker(&[
                "issue",
                "create",
                "-R",
                &repo,
                "--title",
                &format!("Remaining scope: {}", form.pr_title),
                "--body",
                &format!(
                    "{marker}\n\nRemaining scope from partial delivery of {source}:\n\n{reason}"
                ),
            ])?
            .trim()
            .to_string(),
        }
    };
    let value = publish(false, Some(&receipt(&follow_up)))?;
    let pr_url = value["pr_url"].as_str().ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "publication did not return a PR URL; backlinks were not posted",
            None,
            None,
        )
    })?;
    let comment = partial_backlink(&marker, source, pr_url, &follow_up, reason);
    for target in [source.as_str(), follow_up.as_str()] {
        // Query the remote marker on every retry, including after a lost
        // addComment response. Local checkpoints alone cannot close that gap.
        let found = tracker(&["issue", "view", target, "--json", "comments"])?;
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
            tracker(&["issue", "comment", target, "--body", &comment])?;
        }
    }
    Ok(value)
}

fn partial_backlink(marker: &str, source: &str, pr: &str, follow_up: &str, reason: &str) -> String {
    // Leave ample room below GitHub's 65,536-character comment limit even
    // when an agent supplies an exceptionally large incomplete_reason.
    let scope: String = reason.chars().take(8_000).collect();
    let suffix = if scope.len() < reason.len() {
        "\n\nRemaining scope truncated here; see the follow-up for the full scope."
    } else {
        ""
    };
    format!("{marker}\n\nPartial delivery of {source}: {pr}\nFollow-up: {follow_up}\n\nRemaining scope:\n{scope}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backlink_bounds_large_agent_scope_without_embedding_receipt() {
        let body = partial_backlink(
            "<!-- marker -->",
            "source",
            "pr",
            "follow-up",
            &"😀".repeat(100_000),
        );
        assert!(body.len() < 65_536);
        assert!(body.contains("Remaining scope truncated"));
        assert!(body.contains("Partial delivery of source: pr"));
        assert!(body.contains("Follow-up: follow-up"));
    }
}

pub(in crate::agent_task_service) fn partial_tracker_command(args: &[&str]) -> Result<String> {
    let client = if let Some(repo) = args.windows(2).find(|pair| pair[0] == "-R") {
        homeboy_core::git::GhClient::from_repo_arg(repo[1])?
    } else {
        homeboy_core::git::GhClient::for_url(args[2])?
    };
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
