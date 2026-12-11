//! Top-level `execute_lab_offload` orchestration and runner-support hints.

use super::*;

/// Record a freshly synced, remapped agent-task workspace entry: append it to
/// the workspace mapping and emit the matching Lab plan step. Shared by the
/// inline tasks-arg and plan-arg materialization in `run_lab_offload_inner`.
pub(crate) fn record_synced_remapped_workspace_entry(
    plan: HomeboyPlan,
    workspace_mapping: &mut Vec<super::super::super::lab_workspaces::LabWorkspaceMappingEntry>,
    entry: Option<super::super::super::lab_workspaces::LabWorkspaceMappingEntry>,
    step_id: &str,
) -> HomeboyPlan {
    let Some(entry) = entry else {
        return plan;
    };
    workspace_mapping.push(entry.clone());
    with_step(
        plan,
        PlanStep::ready(step_id, step_id)
            .inputs(PlanValues::new().json("workspace", &entry))
            .build(),
    )
}

pub fn execute_lab_offload(request: LabOffloadRequest<'_>) -> Result<LabOffloadOutcome> {
    let _identities = crate::connection::StagingIdentityScope::enter();
    let placement = request.placement_decision.requested;
    // A *pinned* runner is a caller's authority to leave this machine. A
    // *policy-selected* default runner is not — it is only a preference, and
    // the contract still decides whether an automatic offload may happen.
    //
    // Reading this straight off `placement_decision.runner` erased that
    // distinction, because the canonical decision carries the policy-selected
    // default too. Every guard below then behaved as if the operator had typed
    // `--runner`, so controller-owned read-only commands silently relocated to
    // the default Lab runner and could not find their own durable record
    // (#11597, #11599).
    let pinned_runner = request.explicit_runner.or_else(|| {
        request
            .placement_decision
            .runner
            .as_ref()
            .filter(|runner| runner.source == homeboy_lab_contract::RunnerSelectionSource::Explicit)
            .map(|runner| runner.runner_id.as_str())
    });
    let selected_runner = request
        .placement_decision
        .runner
        .as_ref()
        .map(|runner| runner.runner_id.as_str());
    let contract_refusal = |error: Error| {
        homeboy_core::lab_offload::LabRefusal::new(
            homeboy_core::lab_offload::LabRefusingCheck::PlacementContract,
            error.details["problem"].as_str().unwrap_or(&error.message),
        )
        .attach(error, pinned_runner.or(selected_runner))
    };
    let allow_local_fallback = request.placement_decision.permits_local_fallback();
    if request.placement_decision.selected
        == homeboy_lab_contract::EffectiveExecutionPlacement::Local
    {
        if !request.placement_decision.permits_local_execution() {
            return Err(contract_refusal(local_execution_denied_error(
                "canonical placement decision does not authorize local execution",
                None,
            )));
        }
        record_local_outcome(&request)?;
        let plan = with_step(
            base_lab_plan(request.command.as_ref()),
            homeboy_core::plan::PlanStepBuilder::new(
                "lab.select_runner",
                "lab.select_runner",
                PlanStepStatus::Skipped,
            )
            .skip_reason(if placement == homeboy_lab_contract::Placement::Auto {
                "no_selected_runner"
            } else {
                "canonical_local_placement"
            })
            .build(),
        );
        return Ok(run_local(
            plan,
            LocalFallbackReason::CanonicalPlacement(&request.placement_decision),
            LocalFallbackContext::default(),
        ));
    }
    if should_skip_managed_runner_placement(
        placement,
        pinned_runner,
        homeboy_core::resource_policy_context::is_managed_runner_placement_context(),
    ) {
        record_local_outcome(&request)?;
        let reason = LocalFallbackReason::ManagedPlacement;
        return Ok(run_local(
            base_lab_plan(request.command.as_ref()),
            reason,
            LocalFallbackContext::default(),
        ));
    }
    let unsupported_runner_error = |runner_id: &str, message: String| {
        Error::validation_invalid_argument(
            "runner",
            message,
            Some(runner_id.to_string()),
            Some(unsupported_runner_hints(
                runner_id,
                request.normalized_args,
                resolve_lab_runner_hint().hint,
            )),
        )
    };
    let mut plan = base_lab_plan(request.command.as_ref());
    let Some(mut contract) = request.command.clone() else {
        if let Some(runner_id) = pinned_runner {
            if is_build_command(request.normalized_args) {
                return Err(contract_refusal(unsupported_build_lab_error(
                    "runner",
                    Some(runner_id),
                )));
            }
            return Err(contract_refusal(unsupported_runner_error(
                runner_id,
                resolve_lab_runner_hint().unsupported_message,
            )));
        }
        if placement == homeboy_lab_contract::Placement::Lab {
            if is_build_command(request.normalized_args) {
                return Err(contract_refusal(unsupported_build_lab_error(
                    "placement_lab",
                    None,
                )));
            }
            return Err(contract_refusal(local_execution_denied_error(
                "command has no Lab contract",
                None,
            )));
        }
        record_local_outcome(&request)?;
        let reason = LocalFallbackReason::NoContract;
        return Ok(run_local(plan, reason, LocalFallbackContext::default()));
    };

    if !contract.portable {
        let reason = contract
            .local_only_reason
            .as_deref()
            .unwrap_or("command is local-only");
        if let Some(runner_id) = pinned_runner {
            let message = format!(
                "--runner is unavailable for this local-only resource-pressure command. {reason}"
            );
            return Err(contract_refusal(unsupported_runner_error(
                runner_id, message,
            )));
        }
        if placement == homeboy_lab_contract::Placement::Lab {
            return Err(contract_refusal(local_execution_denied_error(reason, None)));
        }
        plan = disabled_select_runner_plan(plan, reason);
        record_local_outcome(&request)?;
        return Ok(run_local(
            plan,
            LocalFallbackReason::LocalOnly(reason),
            LocalFallbackContext::default(),
        ));
    }

    // Commands that explicitly prefer Lab retain that contract regardless of
    // controller pressure. Other portable workspace commands use the single
    // preflight snapshot captured by CliRuntime: cold controllers stay local,
    // while warm/hot controllers may use an eligible default Lab runner.
    //
    // Cheap commands (`offload_only_when_hot`) require a genuinely `hot`
    // machine before auto-offloading, so a merely `warm` controller does not
    // pay the full Lab round-trip for work that finishes faster locally.
    let pressure_offload_severity = (!contract.routing_policy.default_lab_offload
        && placement == homeboy_lab_contract::Placement::Auto
        && contract.source_path_mode
            != homeboy_core::lab_contract::LabSourcePathMode::RunnerResident)
        .then(homeboy_core::resource_policy_context::captured_context)
        .flatten()
        .map(|context| context.severity)
        .filter(|severity| contract.routing_policy.should_pressure_offload(severity));
    if pressure_offload_severity.is_some() {
        contract.routing_policy.default_lab_offload = true;
    }

    // Restores the pre-#11332 contract guard: without a pinned runner, a
    // contract that declares no automatic Lab offload stays on the controller.
    // This is what keeps `agent-task status/logs/diagnose/evidence` and
    // `agent-task providers` resolving against the machine that owns their
    // durable record (#11597, #11599).
    let lab_required = request.placement_decision.required
        == homeboy_lab_contract::ExecutionPlacementRequirement::Lab;
    if pinned_runner.is_none()
        && !contract.routing_policy.default_lab_offload
        && !placement.requests_lab()
        && !lab_required
    {
        record_local_outcome(&request)?;
        let reason = LocalFallbackReason::AutomaticOffloadDisabled;
        return Ok(run_local(plan, reason, LocalFallbackContext::default()));
    }

    preflight_required_git_checkout_workspace(
        contract.workspace_mode_policy,
        request.normalized_args,
    )?;

    let mut observation = OffloadObservation::for_run(
        std::env::var(homeboy_core::observation::ACTIVE_RUN_ID_ENV)
            .ok()
            .or_else(|| {
                request
                    .placement_outcome_target
                    .map(|target| target.agent_task_run_id().to_string())
            })
            .or_else(|| request.durable_run_id.map(str::to_string)),
    );

    let selection_timer = observation.timer.start("stage.lab.selection");
    let selection = request
        .placement_decision
        .runner
        .as_ref()
        .map(|runner| LabRunnerSelection {
            runner_id: runner.runner_id.clone(),
            source: match runner.source {
                homeboy_lab_contract::RunnerSelectionSource::Explicit => {
                    LabRunnerSelectionSource::Explicit
                }
                homeboy_lab_contract::RunnerSelectionSource::Policy => {
                    LabRunnerSelectionSource::Default
                }
            },
            mode: crate::lab_selection::runner_status_tunnel_mode(&runner.runner_id),
        });
    drop(selection_timer);
    let Some(selection) = selection else {
        if placement == homeboy_lab_contract::Placement::Auto {
            fail_if_no_default_runner_accepts_jobs(&contract)?;
        }
        let fallback_reason = if placement == homeboy_lab_contract::Placement::Local {
            LocalFallbackReason::LocalOverride
        } else {
            LocalFallbackReason::NoDefaultRunner
        };
        let reason = fallback_reason.diagnostic();
        plan = with_step(
            plan,
            homeboy_core::plan::PlanStepBuilder::new(
                "lab.select_runner",
                "lab.select_runner",
                PlanStepStatus::Skipped,
            )
            .skip_reason(&reason)
            .build(),
        );
        if placement == homeboy_lab_contract::Placement::Lab || lab_required {
            return Err(contract_refusal(local_execution_denied_error(
                &reason, None,
            )));
        }
        // No runner was selected: record the skip reason as the fallback so the
        // selection metadata consistently explains why this ran locally.
        observation.set_fallback_reason(&reason);
        record_local_outcome(&request)?;
        return Ok(run_local(
            plan,
            fallback_reason,
            LocalFallbackContext {
                observation: Some(&observation),
                ..Default::default()
            },
        ));
    };

    // A runner was selected (explicit or default). Record the attempted
    // selection up front so a later connect/preflight fallback still reports
    // what the offload tried first.
    observation.set_attempted(
        &selection.runner_id,
        selection.source.metadata_value(),
        Some(selection.mode.metadata_value()),
    );

    let default_selection = matches!(selection.source, LabRunnerSelectionSource::Default);
    let offload_reason = if default_selection {
        auto_offload_reason(
            placement,
            pressure_offload_severity.as_deref(),
            &contract.hot_label,
        )
    } else {
        "operator pinned a Lab runner with `--runner`".to_string()
    };
    observation.set_selection_reason(offload_reason.clone());
    let mut messages = Vec::new();
    if default_selection {
        // Make the auto-offload visible up front (#3815): the operator did not
        // ask for a runner explicitly, so spell out that this command is about
        // to leave the local machine and run remotely, on which runner, and how
        // to keep it local. Without this the first sign of remote execution is
        // a confusing remote-specific failure (e.g. a local `@file` that does
        // not exist on the runner).
        let local_hot_hint = if lab_required {
            " Local execution is not permitted for this placement; repair the runner instead of bypassing Lab routing."
        } else if contract.routing_policy.release_gate {
            " Release gates do not fall back to local execution when the runner is unavailable; repair the runner, or pass `--placement local` to run the gate locally on purpose."
        } else {
            " Pass `--placement local` to run it locally instead."
        };
        let auto_offload_signal = format!(
            "Lab offload: auto-selected default {} runner `{}`; this command will run REMOTELY on that runner, not on this machine. Reason: {offload_reason}.{local_hot_hint}",
            selection.mode.label(),
            selection.runner_id
        );
        eprintln!("{auto_offload_signal}");
        messages.push(auto_offload_signal);
    }

    plan = with_step(
        plan,
        PlanStep::ready("lab.select_runner", "lab.select_runner")
            .inputs(
                PlanValues::new()
                    .string("runner_id", &selection.runner_id)
                    .string("source", selection.source.metadata_value())
                    .string("mode", selection.mode.metadata_value()),
            )
            .build(),
    );

    let preparation = observation.timer.time("stage.lab.preflight", || {
        prepare_lab_runner_for_offload(&selection)
    })?;
    match preparation {
        LabRunnerPreparation::Ready { connect_authority } => {
            // A full runner is a readiness failure.
            match preflight_lab_runner_availability(
                &contract,
                &selection,
                connect_authority.as_ref(),
            ) {
                Ok(_) => (),
                Err(error) => {
                    if contract.routing_policy.release_gate
                        && matches!(selection.source, LabRunnerSelectionSource::Default)
                    {
                        return Err(release_gate_local_hot_denied_error(
                            format!(
                                "Release gate `{}` selected default Lab runner `{}` but it cannot accept jobs ({}); release gates do not silently fall back to local execution",
                                contract.hot_label, selection.runner_id, error.message
                            ),
                            "release_gate",
                        ));
                    }
                    if request
                        .placement_decision
                        .verifies_outcome(homeboy_lab_contract::EffectiveExecutionPlacement::Local)
                        && matches!(selection.source, LabRunnerSelectionSource::Default)
                    {
                        let refusal =
                            homeboy_core::lab_offload::LabRefusal::from_details(&error.details)
                                .unwrap_or_else(|| {
                                    homeboy_core::lab_offload::LabRefusal::new(
                                        homeboy_core::lab_offload::LabRefusingCheck::Readiness,
                                        &error.message,
                                    )
                                });
                        let fallback_reason = LocalFallbackReason::RunnerUnavailable(
                            refusal.refused_by,
                            &refusal.reason,
                        );
                        let reason = fallback_reason.diagnostic();
                        observation.set_fallback_reason(&reason);
                        record_local_outcome(&request)?;
                        return Ok(run_local(
                            plan,
                            fallback_reason,
                            LocalFallbackContext {
                                source: Some(selection.source.metadata_value()),
                                runner_id: Some(&selection.runner_id),
                                mode: Some(selection.mode.metadata_value()),
                                observation: Some(&observation),
                                runner_state: Some(refusal.runner_state),
                                ..Default::default()
                            },
                        ));
                    }
                    return Err(error);
                }
            };
            plan = with_step(
                plan,
                PlanStep::ready("lab.connect_runner", "lab.connect_runner").build(),
            );
        }
        LabRunnerPreparation::FallBackLocal { refusal } => {
            let reason = &refusal.reason;
            let runner_id = Some(selection.runner_id.as_str());
            plan = with_step(
                plan,
                homeboy_core::plan::PlanStepBuilder::new(
                    "lab.connect_runner",
                    "lab.connect_runner",
                    PlanStepStatus::Failed,
                )
                .skip_reason(reason.clone())
                .build(),
            );
            // Release-gate routing safety (#4603): when a release gate's
            // default runner cannot be prepared for remote execution (e.g. a
            // stale daemon / version skew or a failed connection), silently
            // falling back to local execution produces a gate result that is
            // not faithful to the routing policy. Fail closed with a clear
            // diagnostic that surfaces the underlying runner reason, rather
            // than letting a stale launcher route the gate to the controller.
            // The operator's explicit route is `--placement local`, when the
            // host placement policy allows local execution.
            if contract.routing_policy.release_gate
                && matches!(selection.source, LabRunnerSelectionSource::Default)
            {
                let error = release_gate_local_hot_denied_error(
                    format!(
                        "Release gate `{}` selected default Lab runner `{}` but could not prepare it for remote execution ({}); release gates do not silently fall back to local execution",
                        contract.hot_label, selection.runner_id, reason
                    ),
                    "release_gate",
                );
                return Err(refusal.attach(error, runner_id));
            }
            if placement == homeboy_lab_contract::Placement::Lab {
                let error = local_execution_denied_error(reason, runner_id);
                return Err(refusal.attach(error, runner_id));
            }
            if !allow_local_fallback {
                let error = selected_runner_fallback_error(
                    &selection,
                    "Lab offload selected a runner but could not prepare it for remote execution",
                    reason,
                    vec![format!(
                        "Reconnect runner `{}` before retrying Lab offload.",
                        selection.runner_id
                    )],
                );
                return Err(refusal.attach(error, runner_id));
            }
            observation.set_fallback_reason(reason);
            record_local_outcome(&request)?;
            return Ok(run_local(
                plan,
                LocalFallbackReason::PreparationFailed(reason),
                LocalFallbackContext {
                    source: Some(selection.source.metadata_value()),
                    runner_id: Some(&selection.runner_id),
                    mode: Some(selection.mode.metadata_value()),
                    observation: Some(&observation),
                    runner_state: Some(refusal.runner_state),
                    ..Default::default()
                },
            ));
        }
    };

    run_lab_offload_inner(request, selection, contract, plan, messages, observation)
}

pub(crate) fn record_local_outcome(request: &LabOffloadRequest<'_>) -> Result<()> {
    let Some(target) = request.placement_outcome_target else {
        return Ok(());
    };
    let run_id = target.agent_task_run_id();
    let outcome = request
        .placement_decision
        .outcome(
            homeboy_lab_contract::EffectiveExecutionPlacement::Local,
            None,
        )
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "execution_placement_outcome",
                "local execution contradicts the canonical placement decision",
                Some(run_id.to_string()),
                None,
            )
        })?;
    homeboy_agents::agent_task_lifecycle::record_execution_placement_outcome(
        run_id,
        &request.placement_decision,
        outcome,
    )
}

/// Why a default-runner offload is leaving the controller, spelled out in the
/// operator-facing offload announcement.
fn auto_offload_reason(
    placement: homeboy_lab_contract::Placement,
    pressure_severity: Option<&str>,
    hot_label: &str,
) -> String {
    if placement.requests_lab() {
        return "`--placement lab` requested Lab execution".to_string();
    }
    if let Some(severity) = pressure_severity {
        return format!("this controller is under `{severity}` resource pressure");
    }
    format!("`{hot_label}` routes this scope to Lab by default")
}

fn should_skip_managed_runner_placement(
    placement: homeboy_lab_contract::Placement,
    explicit_runner: Option<&str>,
    managed_runner_placement: bool,
) -> bool {
    placement == homeboy_lab_contract::Placement::Auto
        && explicit_runner.is_none()
        && managed_runner_placement
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_offload_announcement_names_its_reason() {
        assert_eq!(
            auto_offload_reason(homeboy_lab_contract::Placement::Lab, None, "review lint"),
            "`--placement lab` requested Lab execution"
        );
        assert_eq!(
            auto_offload_reason(
                homeboy_lab_contract::Placement::Auto,
                Some("hot"),
                "review lint"
            ),
            "this controller is under `hot` resource pressure"
        );
        assert!(
            auto_offload_reason(homeboy_lab_contract::Placement::Auto, None, "review test")
                .starts_with("`review test` routes this scope to Lab by default")
        );
    }

    #[test]
    fn explicit_runner_is_not_suppressed_by_resolved_automatic_placement() {
        // A controller re-entering from a managed runner must still honor a new
        // explicit selection so selection can report that runner's own status.
        assert!(should_skip_managed_runner_placement(
            homeboy_lab_contract::Placement::Auto,
            None,
            true,
        ));
        assert!(!should_skip_managed_runner_placement(
            homeboy_lab_contract::Placement::Auto,
            Some("homeboy-lab"),
            true,
        ));
    }
}

pub(crate) fn unsupported_runner_hints(
    runner_id: &str,
    normalized_args: &[String],
    support_hint: String,
) -> Vec<String> {
    let mut hints = vec![support_hint];

    if let Some(commands) = review_lab_fallback_commands(runner_id, normalized_args) {
        hints.push(format!(
            "Scoped `homeboy review` cannot offload yet. Run these full-workspace Lab gates instead: {}; {}.",
            commands.lint, commands.test
        ));
    }

    hints
}
