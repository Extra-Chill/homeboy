//! `agent-task recover`: perform the one correct next step for a durable run
//! (#16049 slice 4, #15925).
//!
//! The step is decided once in `homeboy-agents` from the Cook's durable state.
//! Continuation, regate and rearm are frozen into the existing daemon execution
//! outbox. Only its internal execution-step adapter runs those handlers; the
//! public command returns admission, or optionally observes status/watch.

use homeboy_control_plane_contract::ControlPlaneGatePlacement;
use serde_json::Value;

use homeboy::agents::agent_task_service::{
    self, CookPublishRequest, CookRecoveryOverrides, CookRecoveryPerformer, CookRecoveryRequest,
    CookRegateInputs,
};

use super::super::CmdResult;
use super::run::CookContinueArgs;
use super::RecoverArgs;

pub(crate) fn recovery_preflight(id: &str, rearm: bool) -> homeboy::core::Result<(Value, i32)> {
    super::run::preflight_continue_cook(continuation_args(
        id,
        rearm,
        &CookRecoveryOverrides::default(),
    ))
}

pub(super) fn recover(args: RecoverArgs) -> CmdResult<Value> {
    if args.stop {
        return Ok((stop_refusal(&args.id), 2));
    }
    // Every wait this client performs reports what it waits for, honours
    // SIGINT/SIGTERM and the optional admission bound, and withdraws queued
    // gate work when it stops (#18042).
    let policy = homeboy::core::foreground_wait::ForegroundWaitPolicy {
        admission_timeout: args.admission_timeout,
    };
    let id = args.id.clone();
    let detach = args.detach;
    let regate = args.regate;
    let (report, exit_code) =
        match homeboy::core::foreground_wait::with_foreground_wait(policy, || recover_action(args))
        {
            Ok(result) => result,
            // Keep the error's exit-code class (2 for an unknown or invalid
            // ID) while still answering with a structured failure report.
            Err(error) => {
                let exit_code = crate::commands::utils::response::exit_code_for_error(error.code);
                (
                    serde_json::json!({
                        "run_id": id,
                        "failure": {
                            "code": error.code.as_str(),
                            "message": error.message,
                            "details": error.details,
                        },
                    }),
                    exit_code,
                )
            }
        };
    let exit_code = foreground_stop_exit_code(&report).unwrap_or(exit_code);
    let mut report = agent_task_service::ensure_recover_failure_contract(report, exit_code, &id);
    if regate && exit_code != 0 && report["result"].is_null() {
        report["failure"]["regate_refused"] = Value::Bool(true);
    }
    Ok((
        if detach && exit_code == 0 && report.is_object() {
            detached_receipt(report, &id)
        } else {
            report
        },
        exit_code,
    ))
}

/// `recover` stops nothing itself (#20563): the refusal names the command
/// that stops the Cook and the one that stops only its recovery step.
fn stop_refusal(id: &str) -> Value {
    let quoted = homeboy::core::error::posix_quote_arg(id);
    let cancel = format!("homeboy agent-task cancel {quoted}");
    let cancel_step = format!("homeboy agent-task recover {quoted} --cancel-step");
    serde_json::json!({
        "run_id": id,
        "failure": {
            "code": "agent_task.recover_stop_unsupported",
            "message": format!(
                "recover has no --stop. Stop the Cook (its driver, gates and queued runner work) with `{cancel}`, or stop only an in-flight recovery step with `{cancel_step}`."
            ),
        },
        "next_actions": [cancel, cancel_step],
    })
}

/// `--detach` (#20475), like the default Cook launch: the receipt names the
/// durable run the admitted step belongs to and how to follow it.
fn detached_receipt(mut report: Value, id: &str) -> Value {
    let run_id = report["run_id"].as_str().unwrap_or(id).to_string();
    report["run_id"] = Value::from(run_id.as_str());
    report["status_command"] = Value::from(format!("homeboy agent-task status {run_id}"));
    report["watch_command"] = Value::from(format!("homeboy agent-task status {run_id} --watch"));
    report
}

/// `--replace` whose stopped step has not finished yet admits nothing.
fn cancel_pending_refusal(mut receipt: Value) -> Value {
    let run_id = receipt["run_id"].as_str().unwrap_or_default().to_string();
    receipt["failure"] = serde_json::json!({
        "code": "agent_task.recovery_step_cancel_pending",
        "message": "the recovery step was asked to stop but has not finished; no replacement was admitted",
        "details": { "job_id": receipt["job_id"] },
    });
    receipt["next_actions"] = serde_json::json!([
        format!("homeboy agent-task status {run_id} --watch"),
        format!("homeboy agent-task recover {run_id} --replace --reason '<TEXT>' <RECOVER FLAGS>"),
    ]);
    receipt
}

/// A recovery the client stopped exits with the stop's conventional status:
/// 124 for `--admission-timeout`, 128+N for signal N (#18042).
fn foreground_stop_exit_code(report: &Value) -> Option<i32> {
    [
        "/failure/details/foreground_wait/exit_code",
        "/details/foreground_wait/exit_code",
    ]
    .iter()
    .find_map(|pointer| report.pointer(pointer))
    .and_then(Value::as_i64)
    .and_then(|code| i32::try_from(code).ok())
    .filter(|code| *code != 0)
}

fn recover_action(args: RecoverArgs) -> CmdResult<Value> {
    let wait = args.wait;
    let full = args.full;
    let id = agent_task_service::resolve_recovery_target(&args.id)?;
    let preflight = args.preflight;
    let cancel_step = args.cancel_step;
    let replace = args.replace;
    let key = args
        .idempotency_key
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let candidate_ref = args.candidate_ref.clone();
    let attempt = args.attempt;
    let adoption_model = args.adoption_model.clone();
    let reason = args.reason.clone();
    let recovery = recovery_request(args)?;
    if !preflight {
        let id = agent_task_service::resolve_cook_continuation_run_id(&id)
            .unwrap_or_else(|_| id.clone());
        if cancel_step || replace {
            let receipt = agent_task_service::cancel_recovery_step(
                &id,
                agent_task_service::RECOVERY_STEP_CANCEL_WAIT,
            )?;
            if cancel_step {
                return Ok((receipt, 0));
            }
            if receipt["status"] == "cancel_pending" {
                // The replacement is admitted only once the old step ended.
                return Ok((cancel_pending_refusal(receipt), 1));
            }
        }
        if let Some(receipt) = agent_task_service::reconcile_recovery_runner_step(&id)? {
            return Ok((receipt, 0));
        }
        // A live driver's gate still queued on the Lab moves to the requested
        // placement on the same attempt (#20563).
        if recovery.regate {
            if let Some(report) =
                agent_task_service::replace_live_gate(&id, &recovery.regate_inputs, reason.clone())?
            {
                record_intervention(&report, &id, reason.as_deref())?;
                return Ok((report, 0));
            }
        }
        if let Some(receipt) = agent_task_service::recovery_step_in_flight(&id)? {
            if recovery.regate {
                return Err(agent_task_service::regate_step_in_flight(&receipt));
            }
            return Ok((receipt, 0));
        }
    }
    use homeboy_control_plane_contract::*;
    let replace_interrupted = replace && candidate_ref.is_some();
    let mut replayed = false;
    let parameters = homeboy::agents::recovery_action::RecoverParameters {
        preflight: recovery.preflight,
        regate: recovery.regate,
        unblock: recovery.unblock,
        backend: recovery.overrides.backend,
        selector: recovery.overrides.selector,
        model: recovery.overrides.model,
        acknowledge_model_override: recovery.overrides.acknowledge_model_override,
        timeout_ms: recovery.overrides.timeout_ms,
        candidate_ref,
        attempt,
        adoption_model,
        replace_interrupted,
        // The contract carries regate replacement commands in
        // `corrected_gates`; `regate` disambiguates the two uses.
        corrected_gates: recovery.regate_inputs.gates.or(recovery.corrected_gates),
        external_proof: recovery.regate_inputs.external_proof,
        interrupted_rerun_authorization: recovery.regate_inputs.interrupted_rerun_authorization,
        publish: Some(recovery.publish),
        gate_timeout_seconds: recovery.regate_inputs.gate_timeout_seconds,
        gate_no_progress_timeout_seconds: recovery.regate_inputs.gate_no_progress_timeout_seconds,
        gate_placement: recovery.regate_inputs.placement,
        no_component_lint_gate: recovery.regate_inputs.no_component_lint_gate,
        no_component_test_gate: recovery.regate_inputs.no_component_test_gate,
        admission_timeout: recovery.regate_inputs.admission_timeout,
    };

    // A run with no lifecycle record (an unknown ID or a recipe-only Cook)
    // has no control-plane resource, so the Cook planner answers directly.
    let (report, code) =
        if homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?
            .read_record(&id)
            .is_err()
        {
            homeboy::agents::recovery_action::execute(&id, parameters)?
        } else {
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.into(),
                effect_id: action_effect_id("cli", &id, "recover", &key),
                action: ControlPlaneAction::Recover,
                idempotency_key: key,
                actor: "cli".into(),
                expected_updated_at: None,
                confirmed: true,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_RECOVER_PARAMETERS_SCHEMA.into(),
                    data: serde_json::to_value(parameters)
                        .map_err(|e| homeboy::core::Error::internal_json(e.to_string(), None))?,
                },
            };
            let mut ack = homeboy::agents::orchestration::execute_action_from_current_environment(
                &id, &request,
            )?;
            replayed = ack.outcome == ControlPlaneActionOutcome::AlreadySatisfied;
            match ack.result.data["exit_code"].as_i64() {
                Some(code) => (ack.result.data["report"].take(), code as i32),
                None => (
                    serde_json::json!({
                        "run_id": id,
                        "status": ack.resource.state,
                        "failure": {
                            "code": "agent_task.recover_refused",
                            "message": ack.message,
                        },
                    }),
                    1,
                ),
            }
        };
    // `recover` never exits nonzero without a structured cause (#18845).
    let mut report = agent_task_service::ensure_recover_failure_contract(report, code, &id);
    if !preflight
        && !replayed
        && code == 0
        && (report["admission"].is_object() || report["result"].is_object())
    {
        record_intervention(&report, &id, reason.as_deref())?;
    }
    if let Some(duration) = wait.filter(|_| report["admission"].is_object()) {
        homeboy::core::foreground_wait::observe_signals();
        let run_id = report["run_id"].as_str().unwrap().to_string();
        let (status, exit_code) = super::status::wait_for_recovery_status(&run_id, full, duration)?;
        if status["terminal"] != true {
            report["message"] = serde_json::json!(format!("Timed out; the step stays owned by the daemon. homeboy agent-task status {run_id} --watch"));
            return Ok((report, 1));
        }
        let step_exit = agent_task_service::recovery_step_exit_code(&run_id)?.unwrap_or(exit_code);
        let mut status = status;
        if let Some(summary) = report.get("component_gate_summary") {
            status["component_gate_summary"] = summary.clone();
        }
        return Ok((status, step_exit));
    }
    Ok((report, code))
}

/// Record the operator intervention a performed recovery made.
fn record_intervention(
    report: &Value,
    id: &str,
    reason: Option<&str>,
) -> homeboy::core::Result<()> {
    homeboy::core::observation::store::record_intervention(
        &homeboy::core::observation::ObservationStore::open_initialized()?,
        report["run_id"].as_str().unwrap_or(id),
        "agent-task recover",
        reason,
    )
}

#[cfg(test)]
pub(super) fn recover_with(
    args: RecoverArgs,
    performer: &dyn CookRecoveryPerformer,
) -> CmdResult<Value> {
    let id = args.id.clone();
    let request = recovery_request(args)?;
    let (report, exit_code) = agent_task_service::recover_cook(&id, request, performer)?;
    Ok((
        serde_json::to_value(report)
            .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?,
        exit_code,
    ))
}

/// Translate `recover` flags into the typed request the step decision
/// validates. Replacement-gate and publication inputs are parsed here so a
/// malformed input fails before any durable state is read.
fn recovery_request(mut args: RecoverArgs) -> homeboy::core::Result<CookRecoveryRequest> {
    let overrides = args.overrides();
    if args.preflight && args.replace && !args.regate {
        return Err(homeboy::core::Error::invalid_argument(
            "replace",
            "--preflight with --replace requires --regate",
        ));
    }
    // Gate budgets alone only change a regate; refuse them rather than
    // silently ignoring them (#18556).
    let budgets_only = !args.gates.has_deterministic_gate()
        && (args.gates.gate_timeout_seconds.is_some()
            || args.gates.gate_no_progress_timeout_seconds.is_some());
    if budgets_only && !args.regate {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "regate",
            "--gate-timeout-seconds and --gate-no-progress-timeout-seconds change the budgets of a regate; add --regate",
            Some(args.id.clone()),
            Some(vec![format!(
                "homeboy agent-task recover {} --regate --gate-timeout-seconds <SECONDS> --gate-no-progress-timeout-seconds <SECONDS>",
                args.id
            )]),
        ));
    }
    // `--regate` re-runs gates on the existing candidate; its verify commands
    // and gate budgets replace the declared ones for that regate (#17802).
    let regate_inputs = if args.regate {
        regate_inputs(&mut args)?
    } else {
        CookRegateInputs {
            interrupted_rerun_authorization: args.reason.clone(),
            admission_timeout: args.admission_timeout,
            ..Default::default()
        }
    };
    // Without `--regate`, verification corrects the recipe of a pre-provider
    // failure; an applied candidate is re-verified through `--regate`.
    let corrected_gates = if args.gates.has_deterministic_gate() {
        args.gates.snapshot_file_inputs()?;
        Some(std::mem::take(&mut args.gates).into())
    } else {
        None
    };
    let publish = CookPublishRequest {
        publish: args.publish,
        verify_ci: args.gates.verify_ci,
        partial: args.publish_partial,
        evidence: args
            .evidence
            .as_deref()
            .map(operator_evidence)
            .transpose()?,
        review_form: super::review::supplied_review_form(args.review_form.as_deref())?,
        review_overrides: super::review::parse_review_overrides(&args.review_overrides)?,
        title: args
            .title
            .map(|title| title.trim().to_string())
            .filter(|title| !title.is_empty()),
    };
    Ok(CookRecoveryRequest {
        preflight: args.preflight,
        regate: args.regate,
        regate_inputs,
        unblock: args.replace,
        overrides,
        corrected_gates,
        publish,
    })
}

fn operator_evidence(spec: &str) -> homeboy::core::Result<String> {
    let evidence = match spec.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "evidence",
                format!("cannot read {path}: {error}"),
                None,
                None,
            )
        })?,
        None => spec.to_string(),
    };
    if evidence.trim().is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "evidence",
            "operator evidence must not be empty",
            None,
            None,
        ));
    }
    Ok(evidence)
}

/// `--regate` replacements. Explicit verify commands replace the declared
/// commands whether the candidate's original gates failed, deferred or timed
/// out; an explicitly passed `--gate-timeout-seconds` or
/// `--gate-no-progress-timeout-seconds` (`0` disables it) replaces the
/// recorded per-gate budget, even when it equals the CLI default; `--promotion`
/// with `--reason` records external candidate-bound proof
/// instead of executing gates. Everything else keeps the recorded gate policy.
fn regate_inputs(args: &mut RecoverArgs) -> homeboy::core::Result<CookRegateInputs> {
    let no_component_lint_gate = args.gates.no_component_lint_gate;
    let no_component_test_gate = args.gates.no_component_test_gate;
    if (no_component_lint_gate || no_component_test_gate) && !args.gates.has_deterministic_gate() {
        return Err(homeboy::core::Error::invalid_argument(
            "verify",
            "component gate opt-outs on regate require replacement verification gates",
        ));
    }
    let gate_timeout_seconds = args.gates.gate_timeout_seconds;
    let gate_no_progress_timeout_seconds = args.gates.gate_no_progress_timeout_seconds;
    let external_proof = match (args.promotion.as_deref(), &args.reason) {
        (Some(_), _) if args.gates.has_deterministic_gate() => {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "promotion",
                "--promotion records external proof; it cannot be combined with replacement gates",
                Some(args.id.clone()),
                Some(vec![format!(
                    "homeboy agent-task recover {} --regate --verify '<COMMAND>'",
                    args.id
                )]),
            ))
        }
        (Some(spec), Some(authorization)) => {
            Some(super::review::replacement_gate_proof(spec, authorization)?)
        }
        _ => None,
    };
    let gates = if args.gates.has_deterministic_gate() {
        args.gates.snapshot_file_inputs()?;
        Some(std::mem::take(&mut args.gates).into())
    } else {
        None
    };
    let inputs = CookRegateInputs {
        gates,
        no_component_lint_gate,
        no_component_test_gate,
        gate_timeout_seconds,
        gate_no_progress_timeout_seconds,
        placement: regate_placement(args.placement, &args.id, || {
            homeboy::runner::lab_runner_readiness()
        })?,
        external_proof,
        interrupted_rerun_authorization: args.reason.clone().filter(|_| args.promotion.is_none()),
        admission_timeout: args.admission_timeout,
    };
    inputs.validate_placement()?;
    Ok(inputs)
}

/// The gate placement `--placement` selects for a regate (#19701): `local`
/// runs the gates on this controller, `lab` on the ready Lab runner, and
/// `auto` keeps the Cook's recorded gate placement.
fn regate_placement(
    placement: crate::cli_surface::Placement,
    id: &str,
    readiness: impl FnOnce() -> homeboy::core::Result<homeboy::runner::LabRunnerReadiness>,
) -> homeboy::core::Result<Option<ControlPlaneGatePlacement>> {
    use crate::cli_surface::Placement;
    let alternatives = || agent_task_service::CookRecoveryStep::candidate_regate_actions(id);
    match placement {
        Placement::Auto => Ok(None),
        Placement::Local => Ok(Some(ControlPlaneGatePlacement::Local)),
        Placement::Lab => {
            let readiness = readiness()?;
            match readiness.selected_runner_id {
                Some(runner_id) => Ok(Some(ControlPlaneGatePlacement::Lab { runner_id })),
                None => Err(homeboy::core::Error::validation_invalid_argument(
                    "placement",
                    format!(
                        "regate --placement lab requires a ready Lab runner: {}: {}",
                        readiness.state.as_str(),
                        readiness.reasons.join(", ")
                    ),
                    Some(id.to_string()),
                    Some(vec![
                        agent_task_service::CookRecoveryStep::unavailable_lab_regate_action(id),
                    ]),
                )),
            }
        }
        Placement::LabOrLocal => Err(homeboy::core::Error::validation_invalid_argument(
            "placement",
            "a regate runs its gates in one place; lab-or-local is not supported",
            Some(id.to_string()),
            {
                let (regate, external) = alternatives();
                Some(vec![regate.unwrap_or(external)])
            },
        )),
    }
}

/// Cook continuation arguments for the continuation a step names. Recovery
/// never changes provider route or timeout on its own: only explicit operator
/// `overrides` do.
pub(super) fn continuation_args(
    run_id: &str,
    rearm: bool,
    overrides: &CookRecoveryOverrides,
) -> CookContinueArgs {
    CookContinueArgs {
        cook_or_attempt_id: run_id.to_string(),
        rearm,
        timeout_ms: overrides.timeout_ms,
        backend: overrides.backend.clone(),
        selector: overrides.selector.clone(),
        model: overrides.model.clone(),
        acknowledge_model_override: overrides.acknowledge_model_override,
        full: false,
    }
}

/// Execute only the step frozen by the daemon intent; never admit recursively.
/// The step's report is returned with its exit code rather than dropped, so the
/// execution-step child can publish the step's declared failure as its cause.
pub(crate) fn execute_admitted_step(
    run_id: &str,
    step: &agent_task_service::CookRecoveryStep,
    overrides: &CookRecoveryOverrides,
    regate: &CookRegateInputs,
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    // The daemon-owned step reports its waits to its log and stops on the
    // daemon's SIGTERM, withdrawing queued gate work (#18042).
    let policy = homeboy::core::foreground_wait::ForegroundWaitPolicy {
        admission_timeout: regate.admission_timeout,
    };
    homeboy::core::foreground_wait::with_foreground_wait(
        policy,
        || match execute_admitted_step_with(
            run_id,
            step,
            overrides,
            regate,
            super::run::run_cook_continuation,
        ) {
            Err(error) if error.details["foreground_wait"]["exit_code"].is_i64() => {
                let code = error.details["foreground_wait"]["exit_code"]
                    .as_i64()
                    .unwrap_or(1) as i32;
                Ok((
                    serde_json::json!({"failure": {
                        "code": error.code.as_str(),
                        "message": error.message,
                        "details": error.details,
                    }}),
                    code,
                ))
            }
            result => result,
        },
    )
}

/// The admitted-step adapter with the Cook continuation handler it runs
/// continuation, rearm and override steps through.
pub(super) fn execute_admitted_step_with(
    run_id: &str,
    step: &agent_task_service::CookRecoveryStep,
    overrides: &CookRecoveryOverrides,
    regate: &CookRegateInputs,
    continuation: impl Fn(CookContinueArgs) -> CmdResult<Value>,
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    let performer = homeboy::agents::recovery_action::ControlPlaneRecoveryPerformer;
    if !overrides.is_empty() {
        return continuation(continuation_args(
            run_id,
            overrides.has_route_override(),
            overrides,
        ));
    }
    match step {
        agent_task_service::CookRecoveryStep::Regate
        | agent_task_service::CookRecoveryStep::Reverify => performer.regate(run_id, regate),
        agent_task_service::CookRecoveryStep::Continue { rearm } => {
            agent_task_service::perform_admitted_continuation(run_id, *rearm, || {
                continuation(continuation_args(run_id, *rearm, overrides))
            })
        }
        _ => Err(homeboy::core::Error::validation_invalid_argument(
            "recovery",
            "unsupported admitted step",
            None,
            None,
        )),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::cli_surface::{Cli, Commands};
    use crate::commands::agent_task::AgentTaskCommand;

    /// A Cook whose admission failed before materializing is relaunched from
    /// its recorded admission inputs under a fresh run id, and replaying
    /// `recover` returns that same relaunch instead of admitting another.
    #[test]
    fn recover_relaunches_an_unmaterialized_cook_from_its_admission_inputs() {
        use homeboy::agents::agent_task_lifecycle;
        use sha2::{Digest, Sha256};
        let digest = |bytes: &[u8]| format!("sha256:{:x}", Sha256::digest(bytes));
        crate::test_support::with_isolated_home(|home| {
            let cook_id = "cook-recover-admission";
            let prompt = home.path().join("prompt.txt");
            std::fs::write(&prompt, "Fix it.").unwrap();
            let route = home.path().join("route.txt");
            std::fs::write(&route, "sample:v1:thread:1").unwrap();
            let input_refs = serde_json::json!([
                { "kind": "prompt", "path": prompt, "sha256": digest(b"Fix it."), "argv_token": "homeboy-admission-ref:0:p" },
                { "kind": "notification-route", "path": route, "sha256": digest(b"sample:v1:thread:1"), "argv_token": "homeboy-admission-ref:1:r" },
            ]);
            let manifest_path = home.path().join("manifest.json");
            let manifest = serde_json::to_vec(&input_refs).unwrap();
            std::fs::write(&manifest_path, &manifest).unwrap();
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                cook_id,
                serde_json::json!({
                    "schema": "homeboy/unmaterialized-cook-binding/v1",
                    "request_ref": "sha256:request",
                    "worktree_ref": "repo@branch",
                    "placement": { "requested": "local" },
                    "admission_inputs": {
                        "schema": "homeboy/cook-admission-inputs/v1",
                        "cook_id": cook_id,
                        "argv": ["agent-task", "cook", "--issue", "https://github.com/Extra-Chill/homeboy/issues/18096", "--prompt", "homeboy-admission-ref:0:p", "--notification-route=homeboy-admission-ref:1:r", "--run-id", cook_id],
                        "input_refs": input_refs,
                        "input_manifest": { "kind": "manifest", "path": manifest_path, "sha256": digest(&manifest) },
                    },
                }),
                "blocked_runner_unavailable",
                "runner cannot accept jobs (reasons: pressure)",
            )
            .unwrap();
            store
                .rewrite_record_for_test(cook_id, |record| {
                    record.detached_handoff_for_test().admission = homeboy::agents::agent_task_lifecycle::DetachedAdmission::Failed { reason: String::new(), boundary: homeboy::agents::agent_task_lifecycle::DetachedFailureBoundary::Launch };
                    record.execution_step_for_test().failure = Some(serde_json::json!({
                        "code": "internal.io_error",
                        "message": "admission inputs could not be read after upgrade",
                    }));
                    record
                        .set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                })
                .unwrap();

            // #18845: diagnose must name a command the public recover entry
            // accepts even though admission never wrote a recipe.
            let cli = Cli::try_parse_from(["homeboy", "agent-task", "diagnose", cook_id]).unwrap();
            let Commands::AgentTask(task) = cli.command else {
                panic!("agent-task")
            };
            let AgentTaskCommand::Diagnose(args) = task.command else {
                panic!("diagnose")
            };
            let (diagnosis, _) = super::super::status::diagnose(args).unwrap();
            assert_eq!(
                diagnosis["recovery_step"]["kind"], "relaunch",
                "{diagnosis}"
            );
            assert!(diagnosis["next_commands"][0]
                .as_str()
                .unwrap()
                .contains("agent-task recover"));

            let recover = || {
                let cli = Cli::try_parse_from([
                    "homeboy",
                    "--placement",
                    "local",
                    "agent-task",
                    "recover",
                    cook_id,
                ])
                .unwrap();
                let Commands::AgentTask(task) = cli.command else {
                    panic!("agent-task")
                };
                let AgentTaskCommand::Recover(args) = task.command else {
                    panic!("recover")
                };
                homeboy::agents::agent_task_service::with_scheduling_daemon_start(
                    || Ok(()),
                    || super::recover(args),
                )
                .expect("recover relaunches the Cook")
            };
            let (report, exit_code) = recover();
            assert_eq!(exit_code, 0, "{report}");
            assert_eq!(report["step"]["kind"], "relaunch", "{report}");
            let relaunch_id = report["run_id"].as_str().unwrap().to_string();
            assert_ne!(relaunch_id, cook_id);

            let source = store.read_record(cook_id).unwrap();
            let relaunch = store.read_record(&relaunch_id).unwrap();
            assert_eq!(
                source.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
            assert_eq!(
                source
                    .controller_record()
                    .recovered_by
                    .as_ref()
                    .unwrap()
                    .run_id,
                relaunch_id
            );
            assert_eq!(relaunch.metadata()["recovered_from"]["run_id"], cook_id);
            // The relaunch admits the same request: its admission inputs equal
            // the source's except for the run identity.
            let without_run_id = |record: &agent_task_lifecycle::AgentTaskRunRecord, id: &str| {
                let mut inputs = serde_json::to_value(record.unmaterialized_admission()).unwrap()
                    ["binding"]["admission_inputs"]
                    .clone();
                inputs["cook_id"] = serde_json::Value::Null;
                for argument in inputs["argv"].as_array_mut().unwrap() {
                    if argument == id {
                        *argument = serde_json::Value::Null;
                    }
                }
                inputs
            };
            assert_eq!(
                without_run_id(&relaunch, &relaunch_id),
                without_run_id(&source, cook_id)
            );

            let (replay, exit_code) = recover();
            assert_eq!(exit_code, 0, "{replay}");
            assert_eq!(replay["run_id"], relaunch_id.as_str());
            assert_eq!(replay["result"]["replayed"], true);
            assert_eq!(store.read_records().unwrap().len(), 2, "one relaunch only");
        });
    }

    #[test]
    fn recover_operator_publication_snapshots_evidence_files() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["homeboy", "agent-task", "recover", "cook-1"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        for extra in [
            vec!["--evidence"],
            vec!["--evidence", "passed", "--publish-partial"],
            vec!["--title", "fix: x", "--evidence", "passed"],
            vec!["--title", "fix: x", "--publish-partial"],
        ] {
            assert!(parse(&extra).is_err());
        }
        // `--title` is the publication title the refusal names (#19749).
        let Commands::AgentTask(task) = parse(&["--title", " fix: x "]).unwrap().command else {
            panic!("agent-task")
        };
        let AgentTaskCommand::Recover(args) = task.command else {
            panic!("recover")
        };
        let request = super::recovery_request(args).unwrap();
        assert_eq!(request.publish.title.as_deref(), Some("fix: x"));
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("evidence.txt");
        std::fs::write(&file, "Live acceptance passed.").unwrap();
        let spec = format!("@{}", file.display());
        let Commands::AgentTask(task) = parse(&["--evidence", &spec]).unwrap().command else {
            panic!("agent-task")
        };
        let AgentTaskCommand::Recover(args) = task.command else {
            panic!("recover")
        };
        let request = super::recovery_request(args).unwrap();
        std::fs::remove_file(file).unwrap();
        assert_eq!(
            request.publish.evidence.as_deref(),
            Some("Live acceptance passed.")
        );
        assert!(super::operator_evidence("  ").is_err());
        assert!(super::operator_evidence(&spec).is_err());
    }

    /// #20563: `recover --stop` is not a usage error: it exits 2 and names
    /// the supported stop commands.
    #[test]
    fn recover_stop_names_the_supported_stop_commands() {
        let cli =
            Cli::try_parse_from(["homeboy", "agent-task", "recover", "cook-1", "--stop"]).unwrap();
        let Commands::AgentTask(task) = cli.command else {
            panic!("agent-task")
        };
        let AgentTaskCommand::Recover(args) = task.command else {
            panic!("recover")
        };
        let (report, exit_code) = super::recover(args).unwrap();
        assert_eq!(exit_code, 2, "{report}");
        assert_eq!(
            report["failure"]["code"], "agent_task.recover_stop_unsupported",
            "{report}"
        );
        let message = report["failure"]["message"].as_str().unwrap();
        assert!(
            message.contains("homeboy agent-task cancel cook-1"),
            "{message}"
        );
        assert!(
            message.contains("homeboy agent-task recover cook-1 --cancel-step"),
            "{message}"
        );
    }

    /// #20563: a live driver's gate sits queued on a saturated Lab runner.
    /// `recover --regate --placement local` withdraws the queued job, and the
    /// driver runs the same gate locally on the same attempt; once the gate
    /// has started, re-placement is refused, naming what is allowed instead.
    #[test]
    fn recover_regate_placement_moves_a_live_drivers_queued_lab_gate() {
        use homeboy::agents::agent_task_gate::{self, placement};
        use homeboy::agents::agent_task_lifecycle;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        const RUNNER: &str = "saturated-lab";
        struct SaturatedLab {
            previous: Arc<dyn placement::LabGateTransport>,
            queued: Arc<AtomicBool>,
            withdrawn: Arc<AtomicBool>,
        }
        impl placement::LabGateTransport for SaturatedLab {
            fn declared_runner(&self, command: &str) -> homeboy::core::Result<Option<String>> {
                self.previous.declared_runner(command)
            }
            fn execute(
                &self,
                cwd: &std::path::Path,
                request: &placement::LabGateRequest,
                supervision: Option<&agent_task_gate::GateSupervision>,
            ) -> homeboy::core::Result<placement::LabGateReceipt> {
                if request.runner_id != RUNNER {
                    return self.previous.execute(cwd, request, supervision);
                }
                // The runner never admits the job; only a withdrawal ends it.
                let supervision = supervision.expect("driver gates run supervised");
                let started = std::time::Instant::now();
                loop {
                    self.queued.store(true, Ordering::SeqCst);
                    if supervision.replaces_lab_runner(&request.runner_id) {
                        self.withdrawn.store(true, Ordering::SeqCst);
                        return Err(homeboy::core::Error::new(
                            homeboy::core::ErrorCode::RunnerLabTransportFailure,
                            "queued gate job withdrawn before admission",
                            serde_json::json!({ "withdrawn_before_start": true }),
                        ));
                    }
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(30),
                        "the queued Lab gate was never withdrawn"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }

        crate::test_support::with_isolated_home(|home| {
            let run_id = "cook-gate-replace-attempt-1";
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            let write_live_gate = |admission_wait: serde_json::Value| {
                let now = chrono::Utc::now().to_rfc3339();
                let mut record: agent_task_lifecycle::AgentTaskRunRecord =
                    serde_json::from_value(serde_json::json!({
                        "schema": "homeboy/agent-task-run/v1", "run_id": run_id,
                        "plan_id": "plan", "state": "candidate_recoverable",
                        "submitted_at": now, "plan_path": "/plan",
                    }))
                    .unwrap();
                record.set_promotion_progress_for_test(Some(
                    serde_json::from_value(serde_json::json!({
                        "active": true,
                        "phase": "gate",
                        "gate": "true",
                        "started_at": now,
                        "updated_at": now,
                        "runner_job_id": "job-queued",
                        "admission_wait": admission_wait,
                    }))
                    .unwrap(),
                ));
                *record.metadata_for_test() = serde_json::json!({ "cook_id": "cook-gate-replace" });
                homeboy::agents::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion",
                    serde_json::json!({ "status": "verification_pending" }),
                );
                // This test process is the live driver running the gate.
                record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                    agent_task_lifecycle::RunOwnerRole::Promotion,
                    std::process::id(),
                    None,
                ));
                store.write_record(&record).unwrap();
            };
            let recover = |id: &str| {
                let cli = Cli::try_parse_from([
                    "homeboy",
                    "--placement",
                    "local",
                    "agent-task",
                    "recover",
                    id,
                    "--regate",
                ])
                .unwrap();
                let placement = cli.placement;
                let Commands::AgentTask(task) = cli.command else {
                    panic!("agent-task")
                };
                let AgentTaskCommand::Recover(mut args) = task.command else {
                    panic!("recover")
                };
                args.placement = placement;
                super::recover(args)
            };

            // A gate that already started on the Lab cannot be re-placed.
            write_live_gate(serde_json::Value::Null);
            let (refusal, exit_code) = recover(run_id).unwrap();
            assert_ne!(exit_code, 0, "{refusal}");
            let message = refusal["failure"]["message"].as_str().unwrap();
            assert!(message.contains("already started"), "{message}");
            assert!(
                refusal["failure"]["details"]
                    .to_string()
                    .contains("homeboy agent-task cancel cook-gate-replace"),
                "{refusal}"
            );
            assert!(store
                .read_record(run_id)
                .unwrap()
                .gate_replacement()
                .is_none());

            // The live driver's gate job sits queued on the saturated Lab.
            write_live_gate(serde_json::json!({
                "waiting_for": "queued_for_runner_capacity",
                "next_check_at": chrono::Utc::now().to_rfc3339(),
            }));
            let queued = Arc::new(AtomicBool::new(false));
            let withdrawn = Arc::new(AtomicBool::new(false));
            placement::register_lab_gate_transport(Arc::new(SaturatedLab {
                previous: placement::active_transport(),
                queued: queued.clone(),
                withdrawn: withdrawn.clone(),
            }));
            let workspace = home.path().join("candidate");
            std::fs::create_dir_all(&workspace).unwrap();
            let driver = {
                let store = store.clone();
                let workspace = workspace.clone();
                std::thread::spawn(move || {
                    let gates = agent_task_gate::VerifyGateOptions::default();
                    let supervision = agent_task_gate::GateSupervision {
                        timeout: gates.gate_timeout(),
                        no_progress_timeout: gates.gate_no_progress_timeout(),
                        heartbeat_interval: std::time::Duration::from_millis(10),
                        on_spawn: Arc::new(|_, _| Ok(())),
                        on_heartbeat: Arc::new(|_| Ok(())),
                        placement_override: agent_task_lifecycle::gate_placement_override_source(
                            &store, run_id,
                        ),
                        is_cancelled: Arc::new(|| false),
                    };
                    agent_task_gate::run_gate_command_with_supervision(
                        &workspace,
                        1,
                        "true",
                        agent_task_gate::AgentTaskGateVisibility::Visible,
                        agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
                        None,
                        Some(&supervision),
                        &agent_task_gate::AgentTaskGateEnvironmentPolicy {
                            lab_runner: Some(RUNNER.to_string()),
                            ..Default::default()
                        },
                        &[],
                    )
                })
            };
            while !queued.load(Ordering::SeqCst) {
                assert!(
                    !driver.is_finished(),
                    "the driver's gate never reached the Lab"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!withdrawn.load(Ordering::SeqCst));

            let (report, exit_code) = recover(run_id).unwrap();
            assert_eq!(exit_code, 0, "{report}");
            assert_eq!(report["status"], "gate_replacement_requested", "{report}");
            assert_eq!(report["run_id"], run_id, "{report}");
            assert_eq!(
                report["result"]["gate_replacement"]["withdrawn_runner_job_id"],
                "job-queued"
            );

            let gate = driver.join().unwrap().expect("the re-placed gate runs");
            assert!(
                withdrawn.load(Ordering::SeqCst),
                "the queued job was withdrawn"
            );
            assert_eq!(
                gate.status,
                agent_task_gate::AgentTaskGateStatus::Succeeded,
                "{gate:#?}"
            );
            assert_eq!(gate.environment.lab_runner, None, "the gate ran locally");
            // Same attempt: no new attempt or provider run was created.
            assert_eq!(store.read_records().unwrap().len(), 1);
            assert_eq!(
                agent_task_lifecycle::gate_placement_override(&store.read_record(run_id).unwrap()),
                Some(super::ControlPlaneGatePlacement::Local)
            );
        });
    }

    /// `--cancel-step` only stops the live step; `--replace` composes
    /// with the recovery it admits in its place (#19576).
    #[test]
    fn recover_step_cancel_and_replace_flags_parse() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["homeboy", "agent-task", "recover", "cook-1"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        assert!(parse(&["--cancel-step"]).is_ok());
        assert!(parse(&["--cancel-step", "--regate"]).is_err());
        assert!(parse(&["--cancel-step", "--replace", "--reason", "stop"]).is_err());
        let Commands::AgentTask(preview) = parse(&["--replace", "--reason", "stop", "--preflight"])
            .unwrap()
            .command
        else {
            panic!("agent-task")
        };
        let AgentTaskCommand::Recover(preview) = preview.command else {
            panic!("recover")
        };
        assert!(super::recovery_request(preview).is_err());
        let Commands::AgentTask(task) = parse(&[
            "--replace",
            "--reason",
            "stop",
            "--regate",
            "--verify",
            "true",
        ])
        .unwrap()
        .command
        else {
            panic!("agent-task")
        };
        let AgentTaskCommand::Recover(args) = task.command else {
            panic!("recover")
        };
        assert!(args.replace && args.regate && !args.cancel_step);
    }

    #[test]
    fn recover_regate_replacement_flags_reach_policy_in_preview_and_execution() {
        for preflight in [false, true] {
            for opt_out in [false, true] {
                let cli = Cli::try_parse_from(
                    [
                        "homeboy",
                        "agent-task",
                        "recover",
                        "cook-1",
                        "--regate",
                        "--replace",
                        "--reason",
                        "replace gates",
                        "--verify",
                        "true",
                    ]
                    .into_iter()
                    .chain(preflight.then_some("--preflight"))
                    .chain(
                        opt_out
                            .then_some(["--no-component-lint-gate", "--no-component-test-gate"])
                            .into_iter()
                            .flatten(),
                    ),
                )
                .unwrap();
                let Commands::AgentTask(task) = cli.command else {
                    panic!("agent-task")
                };
                let AgentTaskCommand::Recover(args) = task.command else {
                    panic!("recover")
                };
                let request = super::recovery_request(args).unwrap();
                assert_eq!(request.preflight, preflight);
                assert!(request.unblock);
                assert_eq!(request.regate_inputs.no_component_lint_gate, opt_out);
                assert_eq!(request.regate_inputs.no_component_test_gate, opt_out);
            }
        }
    }

    #[test]
    fn recover_consolidated_arguments_parse() {
        for (extra, valid) in [
            (
                &["--regate", "--promotion", "{}", "--reason", "approved"][..],
                true,
            ),
            (
                &["--regate", "--reason", "retry the interrupted gate"][..],
                true,
            ),
            (&["--regate", "--promotion", "{}"][..], false),
            (&["--evidence", "accepted"][..], true),
            (&["--review-form", "@form.json"][..], true),
            (&["--wait"][..], true),
            (&["--regate", "--detach"][..], true),
            (&["--detach", "--wait"][..], false),
            (&["--detach", "--preflight"][..], false),
            (&["--timeout-ms", "100", "--preflight"][..], true),
            (&["--backend", "test", "--preflight"][..], false),
            (&["--wait=45s", "--admission-timeout", "2m"][..], true),
            (&["--wait=bad"][..], false),
            (&["--admission-timeout", "bad"][..], false),
            (&["--replace", "--reason", "blocker fixed"][..], true),
            (
                &[
                    "--candidate-ref",
                    "abc",
                    "--replace",
                    "--reason",
                    "replace stale adoption",
                ][..],
                true,
            ),
            (&["--replace"][..], false),
        ] {
            let result = Cli::try_parse_from(
                ["homeboy", "agent-task", "recover", "cook-1"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            );
            assert_eq!(
                result.is_ok(),
                valid,
                "{extra:?}: {:?}",
                result.as_ref().err()
            );
            if let Ok(cli) = result {
                let Commands::AgentTask(task) = cli.command else {
                    panic!("agent-task")
                };
                let AgentTaskCommand::Recover(args) = task.command else {
                    panic!("recover")
                };
                if extra[0] == "--wait" {
                    assert_eq!(args.wait, Some(std::time::Duration::from_secs(1800)));
                } else if extra[0] == "--wait=45s" {
                    assert_eq!(args.wait, Some(std::time::Duration::from_secs(45)));
                    assert_eq!(
                        args.admission_timeout,
                        Some(std::time::Duration::from_secs(120))
                    );
                }
            }
        }
    }

    /// An explicit budget always applies, even at the CLI default; without
    /// `--regate` it is refused, never silently ignored (#18556).
    #[test]
    fn recover_regate_gate_budgets_apply_when_passed() {
        let request = |extra: &[&str]| {
            let mut argv = vec!["homeboy", "agent-task", "recover", "cook-1"];
            argv.extend_from_slice(extra);
            let Commands::AgentTask(task) = Cli::try_parse_from(argv).unwrap().command else {
                panic!("agent-task")
            };
            let AgentTaskCommand::Recover(args) = task.command else {
                panic!("recover")
            };
            super::recovery_request(args)
        };
        let regate = request(&[
            "--regate",
            "--gate-timeout-seconds",
            "1800",
            "--gate-no-progress-seconds",
            "0",
        ])
        .unwrap()
        .regate_inputs;
        assert_eq!(regate.gate_timeout_seconds, Some(1800));
        assert_eq!(regate.gate_no_progress_timeout_seconds, Some(0));
        let recorded = request(&["--regate"]).unwrap().regate_inputs;
        assert!(recorded.is_empty(), "{recorded:?}");
        assert!(request(&["--gate-no-progress-timeout-seconds", "600"]).is_err());
    }

    /// #19701: the global `--placement` decides where a regate's gates run,
    /// replacing the Cook's recorded Lab placement; `auto` keeps it.
    #[test]
    fn recover_regate_placement_selects_where_the_gates_run() {
        use super::ControlPlaneGatePlacement;
        use crate::cli_surface::Placement;
        let request = |argv: &[&str]| {
            let cli = Cli::try_parse_from(argv).unwrap();
            let placement = cli.placement;
            let Commands::AgentTask(task) = cli.command else {
                panic!("agent-task")
            };
            let AgentTaskCommand::Recover(mut args) = task.command else {
                panic!("recover")
            };
            // The projection `run_with_placement` performs.
            args.placement = placement;
            super::recovery_request(args).unwrap().regate_inputs
        };
        let local = request(&[
            "homeboy",
            "--placement",
            "local",
            "agent-task",
            "recover",
            "cook-1",
            "--regate",
        ]);
        assert_eq!(local.placement, Some(ControlPlaneGatePlacement::Local));
        let recorded = request(&["homeboy", "agent-task", "recover", "cook-1", "--regate"]);
        assert_eq!(recorded.placement, None);

        let readiness = |selected: Option<&str>| {
            let selected = selected.map(str::to_string);
            move || {
                Ok(homeboy::runner::LabRunnerReadiness {
                    state: if selected.is_some() {
                        homeboy::runner::LabRunnerReadinessState::ConnectedReady
                    } else {
                        homeboy::runner::LabRunnerReadinessState::Absent
                    },
                    selected_runner_id: selected,
                    available_runner_ids: Vec::new(),
                    reasons: vec!["no runner".to_string()],
                    remediation_commands: Vec::new(),
                })
            }
        };
        assert_eq!(
            super::regate_placement(Placement::Lab, "cook-1", readiness(Some("lab-1"))).unwrap(),
            Some(ControlPlaneGatePlacement::Lab {
                runner_id: "lab-1".to_string()
            })
        );
        crate::test_support::with_isolated_home(|home| {
            let policy = home.path().join("policy.json");
            let _policy = crate::test_support::EnvVarGuard::set(
                crate::core::placement_policy::HOST_POLICY_PATH_ENV,
                policy.to_str().unwrap(),
            );
            for (local, expected) in [
                ("allowed", "--placement local"),
                ("denied", "--promotion @FILE --reason '<TEXT>'"),
            ] {
                std::fs::write(
                    &policy,
                    serde_json::json!({ "placement": { "local": local } }).to_string(),
                )
                .unwrap();
                let error =
                    super::regate_placement(Placement::Lab, "cook-1", readiness(None)).unwrap_err();
                assert_eq!(
                    error.details["tried"],
                    serde_json::json!([format!(
                        "homeboy agent-task recover cook-1 --regate {expected}"
                    )]),
                    "local placement {local}: {error:?}"
                );
            }
        });
        assert!(super::regate_placement(Placement::LabOrLocal, "cook-1", readiness(None)).is_err());
    }
}
