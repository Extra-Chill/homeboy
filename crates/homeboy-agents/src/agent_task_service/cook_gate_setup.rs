//! Cook gate setup retries and bounded diagnostics.

use super::cook::*;

/// Automatic promotion retries after a gate setup failure (#15364).
pub(super) const GATE_SETUP_PROMOTION_RETRIES: u32 = 2;

/// Automatic re-gates of the same candidate after its gates could not
/// execute, before the Cook settles it recoverable (#19693).
pub(super) const GATE_UNAVAILABLE_REGATES: u32 = 2;

/// Whether a promotion error is dependency setup for the gates (install,
/// submodules, toolchain materialization) rather than a verdict on the
/// candidate. These are usually environmental (network, registry, a tool
/// installed after the failure), and retrying promotion is idempotent: the
/// candidate is durable and the operation claim is reacquirable after failure.
///
/// A setup failure whose cause is deterministic configuration (for example a
/// Lab gate rejected in preflight for a missing runner `secret_env` ref) is
/// excluded: retrying cannot change it and only multiplies failed Lab runs
/// (#16121).
pub(super) fn is_gate_setup_failure(error: &Error) -> bool {
    error.code == homeboy_core::ErrorCode::DependencyStepFailed
        && error.details["step_id"] == "promotion.gate_setup"
        && error.retryable != Some(false)
        && error.details["cause"]["retry_action"] != "fix_configuration"
}

/// Run promotion, retrying a bounded number of times with backoff when gate
/// setup fails, so an environmental setup failure no longer strands a finished
/// candidate until an operator runs `agent-task recover`. Any other error, and the
/// final setup failure, are returned unchanged.
/// A gate readiness preflight the Lab transport never ran (promisor
/// hydration, a lost terminal receipt, a runner that stayed under pressure or
/// disconnected) proves nothing about the gates. Failing the Cook on it
/// discarded the run before the provider worked, or a continuation's
/// candidate after it did. Let the Cook continue instead: each gate
/// re-observes the runner, and a gate the transport still cannot run defers
/// with the candidate preserved for `agent-task recover` (#18121). A runner
/// that answered "not ready" and every configuration error still fail here.
pub(super) fn defer_gate_preflight_transport_failure(preflight: Result<()>) -> Result<()> {
    match preflight {
        Err(error) if crate::agent_task_gate::placement::is_lab_gate_transport_failure(&error) => {
            homeboy_core::log_status!(
                "warn",
                "gate readiness preflight did not execute on the Lab runner ({}); continuing so the gates re-observe the runner and a non-executed gate defers with the candidate preserved",
                error.message
            );
            Ok(())
        }
        result => result,
    }
}

/// Run promotion, retrying gate setup failures and re-gating a candidate
/// whose gates could not execute, each a bounded number of times with
/// backoff. `on_retry` receives the cause, the retry number, its budget and
/// the delay. Any other result, and the last one once a budget is spent, is
/// returned unchanged.
///
/// A re-gate never repeats a wall-clock timeout under identical conditions
/// (#19792): a timeout on a contended host re-gates with the gate budget
/// doubled, and the same gates timing out again on an uncontended host under
/// the same budget stop re-gating with a diagnosis on each gate.
pub(super) fn promote_with_gate_setup_retries(
    side_effects: &mut CookSideEffects<'_>,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
    mut on_retry: impl FnMut(&str, u32, u32, std::time::Duration),
) -> Result<AgentTaskPromotionReport> {
    let (mut setup_retry, mut regate) = (0, 0);
    let mut scaled_options: Option<CookRequest> = None;
    let mut previous_timeouts: Option<Vec<String>> = None;
    let cook_id = options.identity.cook_id.as_str();
    let fenced_at_start = mission_fenced(lifecycle_store, cook_id);
    loop {
        let options = scaled_options.as_ref().unwrap_or(options);
        // The loop owns re-gating gates that never reached a verdict, so a
        // gate does not also re-run itself inside each promotion.
        let promoted = crate::agent_task_gate::with_caller_regating_unavailable(|| {
            side_effects.promote(lifecycle_store, options, run_id)
        });
        // A cancel during this promotion stopped its gates; the gate it
        // stopped is not a reason to re-gate the cancelled mission.
        if promotion_cancel_requested(lifecycle_store, run_id)
            || (!fenced_at_start && mission_fenced(lifecycle_store, cook_id))
        {
            return promoted;
        }
        let (blocking_reason, cause, retry, budget, delay) = match promoted {
            Err(error)
                if is_gate_setup_failure(&error) && setup_retry < GATE_SETUP_PROMOTION_RETRIES =>
            {
                setup_retry += 1;
                (
                    "gate_setup",
                    format!("gate setup failed: {}", error.message),
                    setup_retry,
                    GATE_SETUP_PROMOTION_RETRIES,
                    gate_setup_retry_delay(setup_retry),
                )
            }
            // Gates that could not execute (environment, capacity, a
            // supervision stop) never judged the candidate: re-gate the same
            // candidate before settling it (#19693). The cook deadline still
            // bounds the wait.
            Ok(mut report)
                if report.status.gate_deferred()
                    && !report.finalization_blocking_gates().any(|gate| {
                        gate.non_retryable_lab_failure()
                            || crate::agent_task_cook_loop::gate_environment_block(gate).is_some()
                    })
                    && regate < GATE_UNAVAILABLE_REGATES
                    && expired_cook_deadline().is_none() =>
            {
                let timeouts = timed_out_gate_ids(&report);
                let contended = report
                    .finalization_blocking_gates()
                    .any(|gate| gate.timed_out_under_contention());
                let budget = options.gates.gate_timeout_seconds;
                if !contended && previous_timeouts.as_ref() == Some(&timeouts) {
                    diagnose_repeated_timeout(&mut report, budget);
                    return Ok(report);
                }
                previous_timeouts = (!timeouts.is_empty() && !contended).then_some(timeouts);
                let mut cause = format!(
                    "gates unavailable: {}",
                    unavailable_gate_names(&report).join(", ")
                );
                if contended {
                    let scaled = budget.max(1).saturating_mul(2);
                    cause.push_str(&format!(
                        " (timed out on a contended host; re-gating with the gate budget scaled from {budget}s to {scaled}s)"
                    ));
                    let mut next = options.clone();
                    next.gates.gate_timeout_seconds = scaled;
                    next.gates.gate_environment.timeout_source =
                        Some(crate::agent_task_gate::GateTimeoutSource::ContentionRetry);
                    scaled_options = Some(next);
                }
                regate += 1;
                (
                    "gate_unavailable",
                    cause,
                    regate,
                    GATE_UNAVAILABLE_REGATES,
                    gate_unavailable_regate_delay(regate),
                )
            }
            result => return result,
        };
        on_retry(&cause, retry, budget, delay);
        let _wait = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .into_guard("promote.retry_backoff")
            .with_blocking_reason(blocking_reason);
        let deadline = std::time::Instant::now() + delay;
        while std::time::Instant::now() < deadline {
            if promotion_cancel_requested(lifecycle_store, run_id)
                || (!fenced_at_start && mission_fenced(lifecycle_store, cook_id))
            {
                return Err(Error::internal_unexpected(
                    "Cook promotion cancelled during retry backoff",
                ));
            }
            std::thread::sleep(
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_secs(1)),
            );
        }
    }
}

/// The continuation's current owner must stop without admitting another gate.
pub(super) fn promotion_cancel_requested(store: &AgentTaskLifecycleStore, run_id: &str) -> bool {
    store.read_record(run_id).is_ok_and(|record| {
        record
            .cook_continuation_work()
            .is_some_and(|work| work.cancel_requested())
    })
}

/// Whether the Cook mission carries a cancellation fence.
pub(super) fn mission_fenced(lifecycle_store: &AgentTaskLifecycleStore, cook_id: &str) -> bool {
    lifecycle_store
        .read_cook_index(cook_id)
        .is_ok_and(|index| index.cancellation_fence.is_some())
}

/// The blocking gates supervision stopped at their wall-clock limit.
fn timed_out_gate_ids(report: &AgentTaskPromotionReport) -> Vec<String> {
    report
        .finalization_blocking_gates()
        .filter(|gate| {
            gate.termination == crate::agent_task_gate::AgentTaskGateTermination::TimedOut
        })
        .map(|gate| gate.id.clone())
        .collect()
}

/// Name a repeated identical timeout on each gate it stopped, instead of
/// re-gating it again under the same conditions (#19792).
fn diagnose_repeated_timeout(report: &mut AgentTaskPromotionReport, budget_seconds: u64) {
    let diagnosis = format!(
        "repeated identical timeout: the gate exceeded the same {budget_seconds}s wall-clock budget on consecutive re-gates without host contention, so re-gating stopped; the suite needs a larger budget or hangs"
    );
    for gate in report.deterministic_gates.iter_mut().filter(|gate| {
        gate.termination == crate::agent_task_gate::AgentTaskGateTermination::TimedOut
    }) {
        if let Some(evidence) = gate.failure_evidence.as_mut() {
            evidence.summary = format!("{}; {diagnosis}", evidence.summary);
            evidence.agent_feedback = format!("{} {diagnosis}.", evidence.agent_feedback);
        }
    }
}

/// The declared gates that never reached a verdict on the candidate.
pub(super) fn unavailable_gate_names(report: &AgentTaskPromotionReport) -> Vec<String> {
    report
        .finalization_blocking_gates()
        .filter(|gate| {
            matches!(
                gate.status,
                crate::agent_task_gate::AgentTaskGateStatus::Deferred
                    | crate::agent_task_gate::AgentTaskGateStatus::Unavailable
            )
        })
        .map(|gate| match gate.non_execution_cause() {
            Some(cause) => format!("`{}`: {cause}", gate.id),
            None => format!("`{}`", gate.id),
        })
        .collect()
}

/// Repair only the historical, unverified fallback. Explicit bases and transport
/// failures retain their original promotion contract and are never rewritten.
pub(super) fn recover_compatibility_cook_base(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &mut CookRequest,
) -> Result<()> {
    if options.identity.initial_plan.metadata["cook_base_resolution"]["source"]
        != "compatibility_fallback"
    {
        return Ok(());
    }
    let target_path = if Path::new(&options.workspace.to_worktree).is_dir() {
        PathBuf::from(&options.workspace.to_worktree)
    } else {
        let Some(target) =
            homeboy_core::worktree_provider::resolve_native_worktree_mutation_target(
                &options.workspace.to_worktree,
            )?
        else {
            return Ok(());
        };
        target.path
    };
    match crate::agent_task_promotion::capture_declared_base(
        &target_path,
        Some(&options.finalization.base),
    ) {
        Ok(_) => return Ok(()),
        Err(error)
            if error.details["field"] == "base_ref"
                && error
                    .message
                    .contains("was not found on origin before promotion gates") => {}
        Err(error) => return Err(error),
    }
    let Some(remote_ref) = homeboy_core::git::default_remote_branch_until(
        &target_path,
        "origin",
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    )?
    else {
        return Err(Error::validation_invalid_argument(
            "base",
            "Cook requires a remote default branch; specify --base",
            None,
            None,
        ));
    };
    let base = remote_ref.strip_prefix("origin/").unwrap_or(&remote_ref);
    let verified = crate::agent_task_promotion::capture_declared_base(&target_path, Some(base))?;
    let resolution = serde_json::json!({
        "base": base,
        "from": remote_ref,
        "source": "remote_head",
        "sha": verified.map(|base| base.sha),
        "evidence_path": target_path,
    });
    let mut recipe = store.load_recipe(&options.identity.cook_id)?;
    recipe.finalization["base"] = serde_json::json!(base);
    for attempt in &mut recipe.attempts {
        if attempt.plan.metadata["cook_base_resolution"]["source"] == "compatibility_fallback" {
            attempt.plan.metadata["cook_base_resolution"] = resolution.clone();
        }
    }
    // The recipe is reconstruction authority. Publish it before the derived
    // controller plan so an interruption cannot restore the guessed base.
    store.persist_recipe(&recipe)?;
    options.finalization.base = base.to_string();
    options.identity.initial_plan.metadata["cook_base_resolution"] = resolution;
    if lifecycle_store.record_exists(&options.identity.initial_run_id)? {
        lifecycle_store.write_controller_plan(
            &options.identity.initial_run_id,
            &options.identity.initial_plan,
        )?;
    }
    Ok(())
}

pub(super) fn gate_setup_retry_delay(retry: u32) -> std::time::Duration {
    #[cfg(test)]
    {
        let _ = retry;
        std::time::Duration::ZERO
    }
    #[cfg(not(test))]
    {
        std::time::Duration::from_secs(30 * u64::from(retry))
    }
}

/// Backoff before re-gating a candidate whose gates could not execute: long
/// enough for host load or runner capacity to change.
pub(super) fn gate_unavailable_regate_delay(regate: u32) -> std::time::Duration {
    #[cfg(test)]
    {
        let _ = regate;
        std::time::Duration::ZERO
    }
    #[cfg(not(test))]
    {
        std::time::Duration::from_secs(120 * u64::from(regate))
    }
}

/// Whether a promotion error is another live owner's exactly-once promotion
/// claim (`operation_in_progress`) rather than a verdict on the candidate.
///
/// A pass that observes `LeaseHeld` did not attempt promotion; the claim's
/// owner is still running the gates and will record its own outcome. That is
/// progress, not a durable failure, so it must not terminalize the Cook or
/// announce "needs attention" (#15472). The decision reuses the claim
/// ledger's own liveness predicate, so a dead or expired owner still falls
/// through to the existing failure path (#10236). A claim owned by this very
/// process cannot be progressing behind us, so it is never treated as live.
pub(super) fn promotion_claim_held_by_live_owner(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    error: &Error,
) -> bool {
    if error.details["field"] != "promotion_operation"
        || error.details["problem"] != "operation_in_progress"
    {
        return false;
    }
    let operation_key = promotion_operation_key(run_id);
    agent_task_lifecycle::operation_lease_is_active_in_store(
        lifecycle_store,
        run_id,
        &operation_key,
    )
    .unwrap_or(false)
}

pub(super) fn promote_with_operation_claim_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    run_id: &str,
) -> Result<AgentTaskPromotionReport> {
    let operation_key = promotion_operation_key(run_id);
    match lifecycle_store.claim_cook_operation(run_id, &operation_key, PROMOTION_CLAIM_LEASE)? {
        // A prior pass already promoted and recorded the result. Load the durable
        // promotion rather than repeating the external effect.
        agent_task_lifecycle::ClaimOutcome::AlreadyCompleted(_) => {
            promote_or_load_attempt_in_store(lifecycle_store, options, run_id)
        }
        // Another pass holds a still-fresh lease. The persisted-promotion read in
        // `promote_or_load_attempt_in_store` still resolves an already-produced promotion;
        // if none exists yet, promotion proceeds (content-addressed and idempotent
        // on disk). Do not mark the claim completed from here — its owner does.
        agent_task_lifecycle::ClaimOutcome::LeaseHeld => {
            let claim = lifecycle_store.operation_claim(run_id, &operation_key)?;
            let mut error = Error::validation_invalid_argument(
                "promotion_operation",
                "operation_in_progress",
                Some(operation_key),
                Some(vec![cook_recovery_command_in_store(
                    lifecycle_store,
                    run_id,
                    &["recover", run_id],
                )]),
            );
            error.details["claim"] = serde_json::to_value(claim).unwrap_or(Value::Null);
            Err(error)
        }
        // This pass owns the operation. Promote, then record the result as the
        // claim's immutable completion.
        agent_task_lifecycle::ClaimOutcome::Acquired(_lease) => {
            let promotion = match promote_or_load_attempt_in_store(lifecycle_store, options, run_id)
            {
                Ok(promotion) => promotion,
                Err(error) => {
                    _lease.fail(bounded_error_diagnostic(&error))?;
                    return Err(error);
                }
            };
            _lease.complete(
                serde_json::to_value(&promotion)
                    .map_err(|error| Error::internal_json(error.to_string(), None))?,
            )?;
            Ok(promotion)
        }
    }
}

pub(crate) fn bounded_error_diagnostic(error: &Error) -> Value {
    let mut details = homeboy_core::redaction::redact_json(&error.details);
    bound_diagnostic_value(&mut details, 0);
    let message = truncate_diagnostic_text(&redact_diagnostic_text(&error.attributed_message()));
    // Select the cause before bounding nested details, which may replace the
    // path with a depth-limit marker in transport-wrapped failures.
    let deepest_cause = deepest_typed_error(&homeboy_core::redaction::redact_json(&error.details))
        .unwrap_or_else(|| {
            serde_json::json!({
                "code": error.code.as_str(),
                "field": details.get("field"),
                "entry_path": details.get("entry_path"),
                "message": message,
            })
        });
    serde_json::json!({
        "status": "failed",
        "code": format!("{:?}", error.code),
        "message": message,
        "details": details,
        "deepest_cause": deepest_cause,
    })
}

/// A failed nested Homeboy command result is more specific than the transport
/// error that carried it. Keep only its typed routing fields in the projection;
/// the enclosing bounded command evidence remains available to full readers.
pub(super) fn deepest_typed_error(value: &Value) -> Option<Value> {
    causal_typed_error(value)
}

pub(super) fn typed_error_at(value: &Value) -> Option<Value> {
    let fields = value.as_object()?;
    (fields.get("schema").and_then(Value::as_str) == Some("homeboy/command-result/v3")
        && fields.get("success").and_then(Value::as_bool) == Some(false))
    .then_some(())?;
    let error = fields.get("error")?.as_object()?;
    let code = error.get("code")?.as_str()?;
    let message = error.get("message")?.as_str()?;
    let mut diagnostic = serde_json::json!({
        "code": code,
        "field": error.get("details").and_then(|details| details.get("field")),
        "message": truncate_diagnostic_text(&redact_diagnostic_text(message)),
    });
    if let Some(path) = error
        .get("details")
        .and_then(|details| details.get("entry_path"))
    {
        diagnostic["entry_path"] = path.clone();
    }
    Some(diagnostic)
}

/// Only an explicitly named `cause` is causal. Provider transcripts and sibling
/// response envelopes are evidence, not a nested failure chain.
pub(super) fn causal_typed_error(value: &Value) -> Option<Value> {
    let fields = value.as_object()?;
    let cause = if typed_error_at(value).is_some() {
        fields
            .get("error")
            .and_then(|error| error.get("details"))
            .and_then(|details| details.get("cause"))
    } else {
        fields.get("cause")
    };
    cause
        .and_then(|cause| causal_typed_error(cause).or_else(|| plain_cause_error(cause)))
        .or_else(|| typed_error_at(value))
}

/// A named `cause` recorded directly as `{code, message}` (for example a gate
/// setup failure's underlying hydration or Lab gate error) is the real failure;
/// without this the projection stops at the generic wrapper message.
pub(super) fn plain_cause_error(value: &Value) -> Option<Value> {
    let fields = value.as_object()?;
    let code = fields.get("code")?.as_str()?;
    let message = fields.get("message")?.as_str()?;
    let mut diagnostic = serde_json::json!({
        "code": code,
        "field": fields.get("details").and_then(|details| details.get("field")),
        "message": truncate_diagnostic_text(&homeboy_core::redaction::redact_string(message)),
    });
    if let Some(path) = fields
        .get("details")
        .and_then(|details| details.get("entry_path"))
    {
        diagnostic["entry_path"] = path.clone();
    }
    Some(diagnostic)
}

pub(super) fn bound_diagnostic_value(value: &mut Value, depth: usize) {
    if depth >= 4 {
        *value = Value::String("[omitted: diagnostic depth limit]".to_string());
        return;
    }
    match value {
        Value::String(text) => *text = truncate_diagnostic_text(text),
        Value::Array(items) => {
            items.truncate(8);
            for item in items {
                bound_diagnostic_value(item, depth + 1);
            }
        }
        Value::Object(entries) => {
            for item in entries.values_mut() {
                bound_diagnostic_value(item, depth + 1);
            }
        }
        _ => {}
    }
}

pub(super) fn truncate_diagnostic_text(text: &str) -> String {
    const LIMIT: usize = 2048;
    if text.len() <= LIMIT {
        text.to_string()
    } else {
        let prefix: String = text.chars().take(LIMIT).collect();
        format!("{prefix}...[truncated]")
    }
}

/// A preceding `key: ` can make the prose redactor consume a following
/// `token=value` as ordinary text. Redact each whitespace-delimited fragment a
/// second time so provider-produced diagnostic prose cannot bypass it.
pub(super) fn redact_diagnostic_text(text: &str) -> String {
    let redacted = homeboy_core::redaction::redact_string(text);
    redacted
        .split_inclusive(char::is_whitespace)
        .map(homeboy_core::redaction::redact_string)
        .collect()
}
