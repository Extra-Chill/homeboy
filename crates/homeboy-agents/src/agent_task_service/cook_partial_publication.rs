//! Explicit publication of an agent-declared partial Cook candidate.

use super::*;

/// Complete an incomplete candidate only with operator evidence and green gates.
pub(crate) fn publish_operator_verified_cook(
    id: &str,
    request: &super::super::CookPublishRequest,
    preflight: bool,
) -> Result<(Value, i32)> {
    publish_operator_verified_cook_with(
        id,
        request,
        preflight,
        &mut RealAgentTaskPrFinalizationBackend,
    )
}

pub(crate) fn publish_operator_verified_cook_with<B: AgentTaskPrFinalizationBackend>(
    id: &str,
    request: &super::super::CookPublishRequest,
    preflight: bool,
    backend: &mut B,
) -> Result<(Value, i32)> {
    let invalid =
        |message: &str| Error::validation_invalid_argument("evidence", message, None, None);
    let evidence = request
        .evidence
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid("operator-verified publication requires non-empty evidence"))?;
    if request.partial || request.review_form.is_some() || !request.review_overrides.is_empty() {
        return Err(invalid("operator acceptance cannot be combined with partial publication or review form replacements"));
    }
    let id = super::super::resolve_cook_continuation_run_id(id)?;
    let recipe = super::super::load_recipe_for_attempt(&id)?
        .ok_or_else(|| invalid("a durable Cook recipe is required"))?;
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let persisted = persisted_promotion_for_attempt(&id)?;
    let promotion = persisted
        .clone()
        .filter(|promotion| {
            promotion.applied_with_passing_verdict()
                && !promotion.deterministic_gates.is_empty()
                && promotion.deterministic_gates.iter().all(|gate| {
                    gate.status == crate::agent_task_gate::AgentTaskGateStatus::Succeeded
                })
        })
        .ok_or_else(|| {
            unproven_gates_refusal(
                "evidence",
                &id,
                persisted.as_ref(),
                "operator acceptance requires passing candidate gates",
            )
        })?;
    let aggregate = store.read_aggregate(&id)?;
    let form = super::super::cook::review_form_from_aggregate(&aggregate)?
        .ok_or_else(|| invalid("a recorded review form is required"))?;
    form.validate(title_policy_for_recipe(&recipe, &id))?;
    let reason = form
        .incomplete_reason()
        .ok_or_else(|| invalid("the agent must have declared incomplete acceptance"))?;
    let record = store.read_record(&id)?;
    if record.metadata.get("partial_delivery").is_some() {
        return Err(invalid(
            "an already partially published candidate cannot be attested as complete",
        ));
    }
    let receipt = RecoveryPublicationReceipt {
        run_id: id.clone(),
        key: "operator_acceptance",
        excludes: "partial_delivery",
        value: json!({
            "evidence": evidence,
            "remaining_scope": reason,
            "promotion": promotion,
        }),
    };
    if record
        .metadata
        .get(receipt.key)
        .is_some_and(|value| value != &receipt.value)
    {
        return Err(invalid(
            "durable metadata already contains a different operator acceptance",
        ));
    }
    let value = recover_cook_pr_with_receipt(
        &id,
        None,
        Vec::new(),
        None,
        preflight,
        backend,
        Some(&receipt),
    )?;
    if preflight && value["status"] == "validated" {
        return Ok((
            json!({"status": "validated", "operator_verified": true, "evidence": evidence}),
            0,
        ));
    }
    let code = i32::from(!matches!(
        value["status"].as_str(),
        Some("review_ready" | "draft_published")
    ));
    Ok((value, code))
}

/// Explicit partial recovery preserves the provider verdict and records its remainder.
pub(crate) fn publish_partial_cook(
    id: &str,
    request: &super::super::CookPublishRequest,
    preflight: bool,
) -> Result<(Value, i32)> {
    publish_partial_cook_with(
        id,
        request,
        preflight,
        &mut RealAgentTaskPrFinalizationBackend,
        &mut partial_tracker_command,
    )
}

pub(crate) fn publish_partial_cook_with<B: AgentTaskPrFinalizationBackend>(
    id: &str,
    request: &super::super::CookPublishRequest,
    preflight: bool,
    backend: &mut B,
    tracker: &mut dyn FnMut(&[&str]) -> Result<String>,
) -> Result<(Value, i32)> {
    if request.review_form.is_some() || !request.review_overrides.is_empty() {
        return Err(Error::validation_invalid_argument(
            "publish-partial",
            "partial publication must retain the agent review form unchanged",
            None,
            None,
        ));
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let recipe = super::super::load_recipe_for_attempt(id)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "a durable Cook recipe is required",
            None,
            None,
        )
    })?;
    let promotion = persisted_promotion_for_attempt(id)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "an applied candidate is required",
            None,
            None,
        )
    })?;
    if !promotion.applied_with_passing_verdict() {
        return Err(unproven_gates_refusal(
            "publish-partial",
            id,
            Some(&promotion),
            "partial publication requires passing candidate gates",
        ));
    }
    let aggregate = store.read_aggregate(id)?;
    let form = super::super::cook::review_form_from_aggregate(&aggregate)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "a recorded review form is required",
            None,
            None,
        )
    })?;
    form.validate(title_policy_for_recipe(&recipe, id))?;
    let reason = form.incomplete_reason().ok_or_else(|| {
        Error::validation_invalid_argument(
            "publish-partial",
            "the agent must declare incomplete with remaining scope",
            None,
            None,
        )
    })?;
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
    let record = store.read_record(id)?;
    if record.metadata.get("operator_acceptance").is_some() {
        return Err(Error::validation_invalid_argument(
            "publish-partial",
            "candidate already has an operator acceptance receipt",
            None,
            None,
        ));
    }
    let receipt = |url: &str| RecoveryPublicationReceipt {
        run_id: id.to_string(),
        key: "partial_delivery",
        excludes: "operator_acceptance",
        value: json!({"follow_up_url": url, "remaining_scope": reason, "source": source}),
    };
    // Validate with the source URL as a stand-in before creating a follow-up.
    // The actual tracker URL is validated again as part of publication.
    if preflight || record.metadata.get("partial_delivery").is_none() {
        let value = recover_cook_pr_with_receipt(
            id,
            None,
            Vec::new(),
            None,
            true,
            backend,
            Some(&receipt(source)),
        )?;
        if value["status"] != "validated" {
            return Ok((value, 1));
        }
        if preflight {
            return Ok((
                json!({"status": "validated", "remaining_scope": reason, "source": source}),
                0,
            ));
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
    let value = recover_cook_pr_with_receipt(
        id,
        None,
        Vec::new(),
        None,
        false,
        backend,
        Some(&receipt(&follow_up)),
    )?;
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
    let code = i32::from(!matches!(
        value["status"].as_str(),
        Some("succeeded_partial" | "review_ready" | "draft_published")
    ));
    Ok((value, code))
}

/// Refuse publication of a candidate without passing gates. A gate that only
/// deferred or timed out never judged the candidate, so the refusal names the
/// path that can still prove it: a regate with operator-supplied gates, whose
/// replacement is recorded as the operator's authorization (#19572).
fn unproven_gates_refusal(
    field: &str,
    run_id: &str,
    promotion: Option<&crate::agent_task_promotion::AgentTaskPromotionReport>,
    refusal: &str,
) -> Error {
    if !promotion.is_some_and(|promotion| promotion.status.gate_deferred()) {
        return Error::validation_invalid_argument(field, refusal, None, None);
    }
    let command = super::super::regate_recovery_command(run_id);
    Error::validation_invalid_argument(
        field,
        format!(
            "{refusal}; the candidate's gates did not fail, they deferred or timed out before judging it. Re-verify it with operator-supplied gates: `{command}`"
        ),
        Some(run_id.to_string()),
        Some(vec![command]),
    )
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

fn partial_tracker_command(args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("gh")
        .args(args)
        .output()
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
