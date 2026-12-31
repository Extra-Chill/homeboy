//! Read-only Cook preview and replay projections.

use homeboy::agents::agent_task_gate::AgentTaskGateVisibility;
use homeboy::core::parsed_command_preflight::{
    captured_result, ParsedCommandPreflightResult, ResourceAdmissionDecision,
};
use sha2::{Digest, Sha256};

use super::run::*;

pub(crate) fn preview_cook(
    args: AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> CmdResult<Value> {
    match compile_cook_preview(args, provenance, captured_result(), None)? {
        CookLaunch::Ready { report, .. } => Ok((report, 0)),
        CookLaunch::Blocked(report) => Ok((report, 1)),
        CookLaunch::Existing(_) => unreachable!("preview does not submit a Cook"),
    }
}

pub(crate) struct ResolvedCookLaunch {
    pub(crate) args: AgentTaskCookArgs,
    pub(crate) repository: Option<ResolvedCookRepository>,
}

pub(crate) enum CookLaunch {
    Ready {
        resolved: Box<ResolvedCookLaunch>,
        report: Value,
    },
    Blocked(Value),
    Existing(Value),
}

pub(crate) struct CookLaunchSubmission<'a> {
    pub(crate) args: &'a mut AgentTaskCookArgs,
    pub(crate) argv: &'a mut Vec<String>,
    pub(crate) local_admission: Option<ResourceAdmissionDecision>,
}

pub(crate) fn compile_cook_preview(
    mut args: AgentTaskCookArgs,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    mut preflight: Option<ParsedCommandPreflightResult>,
    submission: Option<CookLaunchSubmission<'_>>,
) -> homeboy::core::Result<CookLaunch> {
    let mut progress = Vec::new();
    record_preview_phase(&mut progress, "prompt_input");
    default_cook_prompt_from_task_url(&mut args);
    if args
        .dispatch
        .prompt
        .as_deref()
        .is_some_and(|prompt| prompt == "-")
    {
        snapshot_cook_prompt_bounded(&mut args, PREVIEW_STDIN_TIMEOUT)?;
    } else if args.dispatch.prompt.as_deref().is_some_and(|prompt| {
        prompt.starts_with('@')
            && homeboy::agents::agent_task_prompts::stored_prompt_ref_id(prompt).is_none()
    }) {
        args.dispatch.prompt = Some(
            homeboy::agents::agent_task_prompts::read_prompt_input_bounded(
                args.dispatch.prompt.as_deref().expect("prompt source"),
                PREVIEW_STDIN_TIMEOUT,
            )?,
        );
    }
    record_preview_phase(&mut progress, "input_validation");
    let retained_gate_contract = args.gates.has_retained_contract();
    // Authorization is a security boundary, not an unrelated task-input
    // validation, so preserve its precedence over backend guidance.
    validate_cook_source_authority(&args, provenance)?;
    bind_cook_preview_lifecycle(&mut args);
    // Component defaults added during preparation cannot authorize publication.
    let missing_gate_warning = super::run_execution::cook_needs_publication_gate(&args)
        .then(|| missing_cook_verify_gate_error().message);
    let launching = submission.is_some();
    // Launch provisioning checks the already-resolved branch claim below.
    // Don't resolve PR refs separately just to validate that same claim.
    let repository = super::run_execution::prepare_cook_request_for_placement(
        &mut args,
        provenance,
        preflight.as_ref(),
        !launching,
    )?;
    let preview_request = agent_task_dispatch_service::resolve_dispatch_request(
        resolved_dispatch_args_for_cook(&args)?.into(),
    )?;
    agent_task_dispatch_service::require_model_override_acknowledgement(&preview_request)?;
    let mut reservation = None;
    let local_admission = if let Some(submission) = submission {
        if let Some(existing) = precheck_cook_submission(submission.args, submission.argv)? {
            return Ok(CookLaunch::Existing(existing));
        }
        // Only a caller-declared or durably admitted slice head is explicit.
        args.head.clone_from(&submission.args.head);
        if let Some(preflight) = &mut preflight {
            preflight.normalized_args.clone_from(submission.argv);
        }
        reservation = super::run_execution::cook_task_reservation_identity(submission.args);
        submission.local_admission
    } else {
        None
    };
    let result = finish_cook_preview(
        args,
        repository,
        preflight,
        progress,
        (retained_gate_contract, missing_gate_warning),
        launching,
        local_admission,
    );
    if matches!(result, Err(_) | Ok(CookLaunch::Blocked(_))) {
        if let Some((task_url, cook_id)) = reservation {
            if let Err(error) =
                agent_task_service::withdraw_task_cook_reservation(task_url, cook_id)
            {
                eprintln!(
                    "homeboy: could not withdraw Cook reservation: {}",
                    error.message
                );
            }
        }
    }
    result
}

fn finish_cook_preview(
    args: AgentTaskCookArgs,
    repository: Option<ResolvedCookRepository>,
    mut preflight: Option<ParsedCommandPreflightResult>,
    mut progress: Vec<Value>,
    gate_policy: (bool, Option<String>),
    launching: bool,
    local_admission: Option<ResourceAdmissionDecision>,
) -> homeboy::core::Result<CookLaunch> {
    let (retained_gate_contract, missing_gate_warning) = gate_policy;
    let skipped_default_gates = caller_skipped_component_default_gates(
        &args,
        repository.as_ref().map(|repo| &repo.component),
    );
    record_preview_phase(&mut progress, "destination_resolution");
    let (mut args, mut provision, skipped_tests) =
        with_preview_heartbeat(&mut progress, "destination_resolution", || {
            let (args, skipped_tests) = resolve_cook_destination_with_component_gates(
                args,
                repository.as_ref(),
                retained_gate_contract,
            )?;
            let provision = super::run_destination::provision_cook_destination_for_placement(
                &args,
                repository.as_ref(),
                true,
                preflight.as_ref(),
            )?;
            Ok::<_, homeboy::core::Error>((args, provision, skipped_tests))
        })?;
    let mut gates = cook_requested_gates(&args);
    gates.select_extension_inputs()?;
    args.gates.gate_extension_inputs = gates.gate_environment.extension_inputs.clone();
    project_preview_dirty_admission(&mut provision);
    let capacity_path = provision.get("path").and_then(Value::as_str).or_else(|| {
        args.repository_identity
            .as_ref()
            .and_then(|identity| identity.get("repository_path"))
            .and_then(Value::as_str)
    });
    let capacity = capacity_path.map(|path| {
        homeboy::core::cleanup::reconstructable_artifact_capacity_preview(Path::new(path))
    });
    let staging_component = preview_staging_component(&args, &provision)?;
    let base_preparation = if let (Some(path), Some(base)) = (
        provision
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| Path::new(path).is_dir()),
        args.base.as_deref(),
    ) {
        record_preview_phase(&mut progress, "base_preparation");
        let preparation = with_preview_heartbeat(&mut progress, "base_preparation", || {
            homeboy::agents::agent_task_service::prepare_cook_workspace_base(
                Path::new(path),
                base,
                args.dispatch.task_url.as_deref(),
                args.head.as_deref().filter(|_| {
                    args.issue_resolution
                        .as_ref()
                        .is_some_and(agent_task_service::is_cook_pr_rework)
                }),
            )
        })?;
        args.prepared_base_sha = preparation.base_sha.clone();
        serde_json::to_value(preparation)
            .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?
    } else {
        serde_json::json!({
            "schema": "homeboy/cook-base-preparation/v1",
            "declared_base": args.base,
            "base_sha": null,
            "provenance": "workspace_unmaterialized",
            "remote_freshness": "deferred",
            "topology": null,
        })
    };
    provision["base_preparation"] = base_preparation;
    let replay = cook_preview_replay_argv(&args);
    if provision["details"]["worktree_provider_lookup"] == "timed_out" {
        provision["recovery_argv"] = serde_json::json!(replay.argv.clone());
    }
    record_preview_phase(&mut progress, "placement_projection");
    let mut placement = preview_placement_policy_with_admission(&replay.argv, preflight.as_ref());
    let cost_failure = preflight.as_mut().and_then(|preflight| {
        project_materialization_cost(
            &args,
            repository.as_ref(),
            &mut placement,
            preflight,
            local_admission,
        )
    });
    if let Some(failure) = cost_failure {
        let mut resolved = cook_preview_resolved_request(
            &args,
            placement,
            &skipped_default_gates,
            &skipped_tests,
            missing_gate_warning.as_deref(),
        );
        resolved["workspace"] = provision;
        return Ok(CookLaunch::Blocked(cook_preview_result(
            resolved,
            progress,
            replay,
            None,
            Some(failure),
        )));
    }
    if launching {
        if let Some(preflight) = preflight {
            if let Some(context) = preflight.resource_policy.clone() {
                crate::commands::utils::resource_policy::capture_context(context);
            }
            homeboy::core::parsed_command_preflight::capture_result(preflight);
        }
    }
    apply_preview_gate_runner(&mut gates, &placement);
    let defer_lab_gates = placement["selected"] == "lab" || gates.uses_lab_preflight()?;
    gates.preflight_gate_environment_features()?;
    let notification_resolution = homeboy::core::notification_route::current_resolution();
    reject_gates_unexecutable_under_resolved_placement(
        args.gates
            .verify
            .iter()
            .chain(&args.gates.private_verify)
            .cloned(),
    )?;
    let gate_workspace = args.dispatch.cwd.as_deref().map(Path::new).or_else(|| {
        args.to_worktree
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_dir())
    });
    record_preview_phase(&mut progress, "gate_contract_validation");
    let mut gate_contract_validation = validate_gate_contracts(
        args.gates
            .verify
            .iter()
            .chain(&args.gates.private_verify)
            .cloned(),
        gate_workspace,
        &crate::cli_runtime::current_augmented_command_contract(),
    )?;
    gate_contract_validation
        .gates
        .extend(validate_cargo_gate_contracts(
            args.gates
                .verify
                .iter()
                .chain(&args.gates.private_verify)
                .cloned(),
            gate_workspace,
        )?);
    record_preview_phase(&mut progress, "gate_executable_preflight");
    if !defer_lab_gates {
        // Probe gate readiness without hydrating dependencies or running gates.
        with_preview_heartbeat(&mut progress, "gate_executable_preflight", || {
            let (mut gates, workspace) = cook_preflight_gates(&args)?;
            apply_preview_gate_runner(&mut gates, &placement);
            disable_preview_gate_hydration(&mut gates);
            gates.preflight(&workspace)
        })?;
    }
    record_preview_phase(&mut progress, "provider_preflight");

    // Preview binds evidence to the same resolved workspace, but only projects
    // its read-only paths. Cook alone performs the later secure copy.
    let mut compile_args = args.clone();
    let (evidence, evidence_provenance) = if !args.provider_evidence_inputs.is_empty() {
        record_preview_phase(&mut progress, "provider_evidence_projection");
        let workspace = provision["path"].as_str().ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "provider-evidence",
                "provider evidence cannot be projected until Cook has a resolved workspace path",
                None,
                None,
            )
        })?;
        let dispatch = resolved_dispatch_args_for_cook(&args)?;
        let admitted_evidence = admit_provider_evidence_inputs(&args.provider_evidence_inputs)?;
        compile_args.dispatch.prompt = dispatch.prompt;
        let evidence =
            projected_provider_evidence(&args.provider_evidence_inputs, Some(workspace))?;
        let projected_paths = projected_provider_evidence_paths(&evidence);
        rewrite_provider_evidence_prompt(
            &mut compile_args.dispatch.prompt,
            &args.provider_evidence_inputs,
            &admitted_evidence,
            &evidence,
            &projected_paths,
        )?;
        (
            Some(evidence),
            Some(provider_evidence_controller_provenance_from_admitted(
                &args.provider_evidence_inputs,
                &admitted_evidence,
            )),
        )
    } else {
        (None, None)
    };
    record_preview_phase(&mut progress, "plan_compilation");
    let mut plan = compile_cook_plan(&compile_args, provision.clone(), evidence.as_deref())?;
    if let Some(evidence) = evidence {
        for task in &mut plan.tasks {
            if !task.executor.config.is_object() {
                task.executor.config = serde_json::json!({});
            }
            task.executor.config["evidence_inputs"] = serde_json::to_value(&evidence)
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
        }
        plan.metadata["controller_provider_evidence"] =
            serde_json::to_value(evidence_provenance)
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    }
    // Preview reports the route provider readiness binds, never rotation entry
    // 0 claimed as fact (#15854). Lab placement returns the plan unchanged:
    // the runner binds with its own credentials, and the projection says so.
    let catalog = homeboy::agents::agent_task_provider::AgentTaskProviderCatalog::discover();
    let configured_plan = plan;
    let mut plan = validate_cook_provider_execution_plan(&configured_plan, &catalog)?;
    resolve_cook_execution_budget(&args, &mut plan)?;
    let binding_runner_owned = placement["selected"].as_str() == Some("lab");
    if let Some(disclosure) = cook_provider_readiness_disclosure(&plan, binding_runner_owned) {
        eprintln!("{}", disclosure);
    }
    eprintln!("{}", cook_effective_plan_disclosure(&plan));
    plan.metadata["gate_contract_validation"] = serde_json::to_value(&gate_contract_validation)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    preflight_preview_lab_provider_secret_env(&placement, &plan)?;

    let executor = plan
        .tasks
        .first()
        .map(|task| serde_json::to_value(&task.executor).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let mut resolved = cook_preview_resolved_request(
        &args,
        placement,
        &skipped_default_gates,
        &skipped_tests,
        missing_gate_warning.as_deref(),
    );
    resolved["base_preparation"] = provision["base_preparation"].clone();
    if args.preview {
        resolved["dependency_setup"] =
            with_preview_heartbeat(&mut progress, "dependency_setup", || {
                preview_dependency_setup(&args, &provision, &resolved["placement"])
            })?;
    }
    resolved["workspace"] = provision;
    if defer_lab_gates {
        resolved["gates"]["preflight"] =
            serde_json::json!({"status": "deferred", "reason": "preview does not stage Lab gates"});
    }
    apply_preview_worktree_capacity(
        &mut resolved,
        capacity.as_ref(),
        args.repository_identity.as_ref(),
    );
    resolved["gate_inputs"] = serde_json::to_value(&args.gates.gate_inputs)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    resolved["gate_contract_validation"] =
        preview_gate_contract_disclosure(&gate_contract_validation, &args.gates.verify);
    resolved["provider"] = executor;
    resolved["provider_readiness"] =
        cook_provider_readiness_projection(&configured_plan, &plan, binding_runner_owned);
    resolved["retry_budget"] = plan.metadata["cook_retry_policy"].clone();
    resolved["notification_resolution"] = serde_json::to_value(notification_resolution)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
    attach_preview_staging_component(&mut resolved, staging_component.as_ref());
    Ok(CookLaunch::Ready {
        resolved: Box::new(ResolvedCookLaunch { args, repository }),
        report: cook_preview_result(resolved, progress, replay, None, None),
    })
}

fn project_materialization_cost(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    placement: &mut Value,
    preflight: &mut ParsedCommandPreflightResult,
    local_admission: Option<ResourceAdmissionDecision>,
) -> Option<Value> {
    use super::cook_materialization::{
        apply_budget, budget_reason, estimate, observe_local_admission,
    };
    let runner = preflight.placement.runner.as_ref()?;
    let cost = match estimate(args, repository, &runner.runner_id) {
        Ok(cost) => cost,
        Err(_) => {
            placement["materialization_estimate"] = serde_json::json!({"status": "unavailable"});
            return None;
        }
    };
    placement["materialization_estimate"] = serde_json::json!(cost);
    if placement["requested"] != "auto" || budget_reason(&cost).is_none() {
        return None;
    }
    match apply_budget(
        preflight,
        &cost,
        local_admission.unwrap_or_else(observe_local_admission),
    ) {
        Ok(()) => {
            placement["selected"] = serde_json::json!("local");
            placement
                .as_object_mut()
                .expect("placement object")
                .remove("selected_runner");
            placement["fallback_reason"] = serde_json::json!(preflight.placement.fallback.reason);
            placement["admission"] = render_cook_admission(
                crate::commands::infra::route::cook_admission_decision(preflight),
            );
            None
        }
        Err(error) => {
            let next_action = "Pass --placement lab to accept the estimated transfer.";
            placement["admission"] = render_cook_admission(
                crate::commands::infra::route::CookAdmissionDecision::Blocked {
                    reason: error.message.clone(),
                    next_action: Some(next_action.into()),
                },
            );
            Some(
                serde_json::json!({"code": error.code.as_str(), "message": error.message, "next_action": next_action}),
            )
        }
    }
}

pub(super) fn preflight_cook_gates(args: &AgentTaskCookArgs) -> homeboy::core::Result<()> {
    let (mut gates, workspace) = cook_preflight_gates(args)?;
    preflight_resolved_cook_gates(&mut gates, &workspace)
}

/// The gate policy and workspace Cook admission preflights, self-review
/// included.
fn cook_preflight_gates(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<(homeboy::agents::agent_task_gate::VerifyGateOptions, PathBuf)> {
    let mut gates = cook_requested_gates(args);
    let workspace = cook_gate_preflight_workspace(args)?;
    gates.gate_environment.component_cwd = args
        .repository_identity
        .as_ref()
        .and_then(|identity| identity["component_cwd"].as_str())
        .map(str::to_owned);
    gates.gate_environment.admitted_component_id =
        homeboy::agents::agent_task_service::admitted_component_id(
            args.repository_identity.as_ref(),
        );
    Ok((gates, workspace))
}

fn preview_dependency_setup(
    args: &AgentTaskCookArgs,
    provision: &Value,
    placement: &Value,
) -> homeboy::core::Result<Value> {
    let Ok((mut gates, source)) = cook_preflight_gates(args) else {
        return Ok(
            serde_json::json!({ "steps": [], "deferred": "source checkout is not available" }),
        );
    };
    let workspace = provision["path"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_dir())
        .unwrap_or(&source);
    if !workspace.is_dir() {
        return Ok(
            serde_json::json!({ "steps": [], "deferred": "source checkout is not available" }),
        );
    }
    apply_preview_gate_runner(&mut gates, placement);
    // Preview reports what it can resolve; an unresolvable dependency plan
    // (for example a component with no deps provider) must not fail preview.
    match homeboy::agents::agent_task_service::plan_cook_dependency_setup(
        workspace,
        &gates,
        placement["selected"] == "lab",
    ) {
        Ok(steps) => Ok(serde_json::json!({ "steps": steps })),
        Err(error) => Ok(serde_json::json!({
            "steps": [],
            "unavailable": error.message,
            "code": error.code.as_str(),
        })),
    }
}

fn cook_requested_gates(
    args: &AgentTaskCookArgs,
) -> homeboy::agents::agent_task_gate::VerifyGateOptions {
    let mut gates: homeboy::agents::agent_task_gate::VerifyGateOptions = args.gates.clone().into();
    args.repro.apply_to(&mut gates);
    args.self_review.apply_to(&mut gates);
    gates.withhold_gate_output = args.withhold_gate_output;
    gates.moved_target = args.moved_target;
    gates
}

fn disable_preview_gate_hydration(gates: &mut homeboy::agents::agent_task_gate::VerifyGateOptions) {
    gates.hydrate_dependencies = false;
    gates.gate_environment.hydrate_dependencies = false;
    gates.gate_environment.hydrate_rust_cache = false;
}

fn apply_preview_gate_runner(
    gates: &mut homeboy::agents::agent_task_gate::VerifyGateOptions,
    placement: &Value,
) {
    if placement["selected"] == "lab" {
        gates.gate_environment.lab_runner = placement["selected_runner"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| gates.gate_environment.lab_runner.clone());
    }
}

pub(super) fn cook_gate_preflight_workspace(
    args: &AgentTaskCookArgs,
) -> homeboy::core::Result<PathBuf> {
    // Configured components deliberately omit repository_path from their
    // durable identity. Resolve their checkout instead of snapshotting the
    // controller's unrelated invocation directory during Lab preflight.
    let workspace = args
        .dispatch
        .cwd
        .as_deref()
        .map(Path::new)
        .or_else(|| {
            args.repository_identity
                .as_ref()
                .and_then(|identity| identity["repository_path"].as_str())
                .map(Path::new)
        })
        .map(Path::to_path_buf);
    let workspace = match workspace {
        Some(workspace) => Some(workspace),
        None => cook_component_id(args)
            .map(cook_component_path_for_repository_name)
            .transpose()?
            .flatten(),
    };
    // A destination that already exists is a checkout of the repository too.
    let workspace = match workspace {
        Some(workspace) => Some(workspace),
        None => args
            .to_worktree
            .as_deref()
            .map(cook_workspace_path)
            .transpose()?
            .flatten(),
    };
    if let Some(workspace) = workspace {
        return Ok(workspace);
    }
    let invocation = std::env::current_dir()
        .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
    let Some(repo) = args.dispatch.repo.primary() else {
        return Ok(invocation);
    };
    // The invocation directory gates only when it is a checkout of the
    // requested repository. Any other directory would fingerprint unrelated
    // (or non-Git) content and fail later as a gate-candidate error (#20440).
    if invocation_checks_out_repository(&invocation, repo) {
        return Ok(invocation);
    }
    Err(unresolved_cook_checkout_error(args, repo, &invocation))
}

fn invocation_checks_out_repository(invocation: &Path, repo: &str) -> bool {
    let Some(root) = homeboy::core::git::repo_root(invocation) else {
        return false;
    };
    let wanted = normalize_repository_name(repo);
    let named = |name: &str| !name.is_empty() && normalize_repository_name(name) == wanted;
    homeboy::core::git::remote_origin_url(&root).is_some_and(|remote| named(&remote))
        || root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(named)
}

fn unresolved_cook_checkout_error(
    args: &AgentTaskCookArgs,
    repo: &str,
    invocation: &Path,
) -> homeboy::core::Error {
    let requested = args
        .repository_identity
        .as_ref()
        .and_then(|identity| identity["remote_url"].as_str())
        .unwrap_or(repo);
    homeboy::core::Error::validation_invalid_argument(
        "repo",
        format!(
            "no local checkout or registered component resolves `--repo {requested}`, and the invocation directory `{}` is not a checkout of it; clone it and pass `--repo <checkout path>`, or register it as a component",
            invocation.display()
        ),
        Some(requested.to_string()),
        Some(vec![
            format!("git clone {requested} <checkout path>"),
            "homeboy agent-task cook --repo <checkout path> ...".to_string(),
        ]),
    )
}

pub(super) fn preflight_resolved_cook_gates(
    gates: &mut homeboy::agents::agent_task_gate::VerifyGateOptions,
    workspace: &Path,
) -> homeboy::core::Result<()> {
    if let Some(result) = homeboy::core::parsed_command_preflight::captured_result() {
        if result.placement.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab {
            gates.gate_environment.lab_runner = result
                .placement
                .runner
                .map(|runner| runner.runner_id)
                .or(gates.gate_environment.lab_runner.clone());
        }
    }
    gates.select_extension_inputs()?;
    gates.preflight(workspace)
}

pub(super) fn preflight_preview_lab_provider_secret_env(
    placement: &Value,
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<()> {
    if placement.get("selected").and_then(Value::as_str) != Some("lab") {
        return Ok(());
    }
    let Some(runner_id) = placement.get("selected_runner").and_then(Value::as_str) else {
        return Ok(());
    };
    let required = homeboy::runner::agent_task_runner_provider_secret_env_names(plan);
    if required.is_empty() {
        return Ok(());
    }
    let inventory = homeboy::runner::runner_secret_identity_inventory(runner_id)?;
    let missing = required
        .into_iter()
        .filter(|name| !inventory.identities.contains(name))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(homeboy::core::Error::validation_invalid_argument(
        "secret-env",
        format!(
            "selected Lab runner `{runner_id}` is missing required secret identity reference(s): {}",
            missing.join(", ")
        ),
        Some(runner_id.to_string()),
        Some(vec![
            "Configure these names in the selected runner's secret_env map before Cook dispatch.".to_string(),
            format!("Inspect redacted references with `homeboy runner env {runner_id}`."),
        ]),
    ))
}

pub(super) fn preview_staging_component(
    args: &AgentTaskCookArgs,
    provision: &Value,
) -> homeboy::core::Result<Option<Value>> {
    let component_id = homeboy::agents::agent_task_service::admitted_component_id(
        args.repository_identity.as_ref(),
    );
    let Some(path) = provision
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| Path::new(path).is_dir())
    else {
        return Ok(component_id.map(|component_id| {
            serde_json::json!({
                "component_id": component_id,
                "resolved": false,
            })
        }));
    };
    let component =
        homeboy::core::deps::resolve_checkout_component(component_id.as_deref(), Path::new(path))?;
    Ok(Some(serde_json::json!({
        "component_id": component.id,
        "resolved": true,
    })))
}

pub(super) fn attach_preview_staging_component(
    resolved: &mut Value,
    staging_component: Option<&Value>,
) {
    if let Some(staging_component) = staging_component {
        resolved["staging_component"] = staging_component.clone();
    }
}

pub(super) fn cook_preview_result(
    resolved: Value,
    progress: Vec<Value>,
    replay: PreviewReplayArgv,
    provider: Option<Value>,
    failure: Option<Value>,
) -> Value {
    let mut result = serde_json::json!({
        "schema": "homeboy/agent-task-cook-preview/v1",
        "mutates": false,
        "resolved": resolved,
        "progress": progress,
        "replay_argv": replay.argv,
        "replay_requires": replay.requires,
    });
    if let Some(provider) = provider {
        result["resolved"]["provider"] = provider;
    }
    if let Some(failure) = failure {
        result["failure"] = failure;
    } else if let Some(failure) = cook_preview_blocked_admission_failure(&result["resolved"]) {
        result["failure"] = failure;
    }
    result
}

pub(super) fn cook_preview_blocked_admission_failure(resolved: &Value) -> Option<Value> {
    let admission = resolved.get("placement")?.get("admission")?;
    if admission.get("state").and_then(Value::as_str) != Some("blocked") {
        return None;
    }
    let blocker = admission.get("remaining_blocker").and_then(Value::as_str)?;
    let mut failure = serde_json::json!({ "message": blocker });
    if let Some(next_action) = admission.get("next_action").cloned() {
        failure["next_action"] = next_action;
    }
    Some(failure)
}

pub(super) fn apply_preview_worktree_capacity(
    resolved: &mut Value,
    capacity: Option<&Value>,
    repository_identity: Option<&Value>,
) {
    let Some(capacity) = capacity else { return };
    resolved["workspace"]["capacity"] = capacity.clone();
    let allocates_controller_worktree = resolved["workspace"]["kind"] == "native"
        && resolved["workspace"]["action"] == "planned_create";
    let provider_on_lab = resolved["placement"]["selected"].as_str() == Some("lab")
        || resolved["placement"]["requested"].as_str() == Some("lab");
    if capacity["state"] != "shortfall" || (provider_on_lab && !allocates_controller_worktree) {
        return;
    }
    if provider_on_lab {
        // A Lab-placed Cook's planned controller worktree is a plain source
        // checkout: the provider attempt and deterministic gates run on the
        // admitted runner, so no dependency hydration or build output lands
        // here. Size admission to that checkout instead of the flat
        // reconstructable-artifact reserve (#16149).
        let source = cook_checkout_estimate_source(repository_identity, &resolved["workspace"]);
        let estimate = source.as_deref().and_then(|path| {
            homeboy::core::cleanup::estimated_checkout_allocation_bytes(Path::new(path))
        });
        let inspection_path = repository_identity
            .and_then(|identity| identity.get("repository_path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(required_bytes) = estimate {
            let available_bytes = capacity["available_bytes"].as_u64();
            resolved["workspace"]["capacity"]["lab_checkout_allocation"] = serde_json::json!({
                "estimated_bytes": required_bytes,
                "source": source,
            });
            if available_bytes.is_some_and(|available| available >= required_bytes) {
                return;
            }
            let available = available_bytes
                .map(|available| available.to_string())
                .unwrap_or_else(|| "an unmeasured number of".to_string());
            let blocker = format!(
                "local worktree filesystem cannot hold this Lab-placed Cook's plain source checkout: ~{required_bytes} bytes needed, {available} bytes available"
            );
            let next_action = worktree_artifact_inspection_action(
                inspection_path.as_deref().or(source.as_deref()),
            );
            let capacity = resolved["workspace"]["capacity"].clone();
            resolved["placement"]["admission"] = render_cook_admission(
                crate::commands::infra::route::CookAdmissionDecision::Blocked {
                    reason: blocker,
                    next_action: Some(next_action),
                },
            );
            resolved["placement"]["admission"]["capacity"] = capacity;
            return;
        }
        // Without a readable source tree the checkout cannot be sized;
        // fall through to the reserve-based blocker below (fail closed).
    }
    let shortfall = capacity["shortfall_bytes"].as_u64().unwrap_or_default();
    let blocker =
        format!("local worktree filesystem is {shortfall} bytes below its configured reserve");
    // The reserve shortfall only words a hint; the operator's cleanup command
    // measures the merged worktrees that actually hold reclaimable space on
    // demand (#16396).
    resolved["placement"]["admission"] = render_cook_admission(
        crate::commands::infra::route::CookAdmissionDecision::Blocked {
            reason: blocker,
            next_action: Some("homeboy worktree cleanup --dry-run".to_string()),
        },
    );
    resolved["placement"]["admission"]["capacity"] = capacity.clone();
}

/// The bounded inspection that reports the specific worktrees holding
/// reconstructable dependency dirs (`node_modules`, `vendor`, `target`) — the
/// entries that actually free controller space — scoped to the Cook's
/// repository when one is known.
pub(super) fn worktree_artifact_inspection_action(repository: Option<&str>) -> String {
    repository
        .map(|repository| {
            format!(
                "homeboy cleanup artifacts --path '{}' --all-worktrees --sort size --limit 100",
                repository.replace('\'', "'\\''")
            )
        })
        .unwrap_or_else(|| "homeboy cleanup --include repo-artifacts".to_string())
}

/// The existing local repository whose HEAD tree sizes a planned controller
/// checkout: the attested repository path, the resolved identity's workspace
/// path, or the provisioning intent's repository when it names a path.
pub(super) fn cook_checkout_estimate_source(
    repository_identity: Option<&Value>,
    workspace: &Value,
) -> Option<String> {
    [
        repository_identity.and_then(|identity| identity.get("repository_path")),
        repository_identity.and_then(|identity| identity.get("workspace_path")),
        workspace.pointer("/intent/repo"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|path| Path::new(path).is_dir())
    .map(str::to_string)
}

/// Project the candidate gate order and use snapshotted provenance rather than
/// re-reading files or guessing from the contents of shell programs.
fn cook_preview_gate_entries(args: &AgentTaskCookArgs) -> Vec<Value> {
    let mut gates = cook_requested_gates(args);
    gates.include_repro_in_candidate_gates();
    let mut sources = gates.input_sources.iter().map(Some).collect::<Vec<_>>();
    let mut entries = Vec::new();
    for (visibility, programs) in [
        (AgentTaskGateVisibility::Visible, &gates.verify),
        (AgentTaskGateVisibility::Private, &gates.private_verify),
    ] {
        for (index, program) in programs.iter().enumerate() {
            let digest = format!("sha256:{:x}", Sha256::digest(program.as_bytes()));
            // Consume each matching source once. Inline and file inputs can
            // contain identical commands and still represent separate gates.
            let provenance = sources
                .iter_mut()
                .find(|source| {
                    source.is_some_and(|source| {
                        source.visibility == visibility && source.sha256 == digest
                    })
                })
                .and_then(Option::take);
            let kind = provenance.map(|source| source.source_kind.as_str());
            if visibility == AgentTaskGateVisibility::Private {
                let source = if kind == Some("file") {
                    "private-verify-file"
                } else {
                    "private-verify"
                };
                entries.push(json!({"visibility": "private", "source": source}));
                continue;
            }
            let (source, path) = if index >= args.gates.verify.len() {
                let repro_index = args.repro.repro.iter().position(|repro| repro == program);
                let path =
                    repro_index.and_then(|index| args.repro.snapshotted_repro_files.get(&index));
                (
                    if path.is_some() {
                        "repro-file"
                    } else {
                        "repro"
                    },
                    path,
                )
            } else {
                let source = match kind {
                    Some("file") => "verify-file",
                    Some("verify-bench") => "verify-bench",
                    Some("component-default") => "component-default",
                    Some("extension-inferred") => "extension-inferred",
                    Some("homeboy-injected") => "homeboy-injected",
                    _ => "verify",
                };
                (source, provenance.and_then(|source| source.path.as_ref()))
            };
            let label = homeboy::agents::agent_task_gate::gate_label(program, provenance)
                .unwrap_or_else(|| format!("gate-{}", entries.len() + 1));
            let entry = match path {
                Some(path) if matches!(source, "verify-file" | "repro-file") => {
                    json!({
                        "visibility": "public", "source": source, "label": label, "path": path,
                        "first_line": program.lines().next().unwrap_or_default(),
                    })
                }
                _ => {
                    json!({"visibility": "public", "source": source, "label": label, "command": program})
                }
            };
            entries.push(entry);
        }
    }
    entries
}

pub(super) fn cook_preview_resolved_request(
    args: &AgentTaskCookArgs,
    placement: Value,
    skipped_component_default_gates: &[String],
    skipped_tests: &[String],
    missing_gate_warning: Option<&str>,
) -> Value {
    let gate_entries = cook_preview_gate_entries(args);
    let private_gates = gate_entries
        .iter()
        .filter(|gate| gate["visibility"] == "private")
        .count();
    serde_json::json!({
        "repository": cook_provision_repository(args),
        "component": cook_component_id(args),
        "repository_identity": args.repository_identity,
        "worktree": args.to_worktree,
        "base": args.base,
        "base_preparation": {
            "schema": "homeboy/cook-base-preparation/v1",
            "declared_base": args.base,
            "base_sha": null,
            "provenance": "resolution_deferred",
            "remote_freshness": "deferred",
            "topology": null,
        },
        "head": args.head,
        "issue_resolution": args.issue_resolution,
        "placement": placement,
        "workspace": null,
        "provider": null,
        "gates": {
            "public": gate_entries.len() - private_gates,
            "private": private_gates,
            "entries": gate_entries,
            "missing_gate_warning": missing_gate_warning,
            "extension_inputs": args.gates.gate_extension_inputs,
            "toolchain_check": "Gate executables are resolved at preview; declared toolchain probes run when the Cook is submitted",
            // The effective per-gate limits a Lab runner enforces (#15792).
            // On Lab, dependency setup and the gate command share this one
            // time limit (#16938).
            "timeout_seconds": args.gates.effective_gate_timeout_seconds().max(1),
            // Zero means the no-progress deadline is disabled.
            "no_progress_timeout_seconds": args.gates.effective_gate_no_progress_timeout_seconds(),
            // A repro must fail on base and pass on the candidate (#17653).
            "repro": args.repro.repro,
            "repro_warning": (!args.repro.is_declared())
                .then_some(homeboy::agents::agent_task_gate::NO_REPRO_GATE_WARNING),
            // Component defaults the caller's gates replace without covering
            // (#20443). Cook still runs only the caller's gates.
            "skipped_component_defaults": skipped_component_default_gates,
            "skipped_tests": skipped_tests,
        },
        "publication": {
            "finalize": !args.no_finalize,
            "ship": args.ship,
            "draft": args.draft_pr || !args.repro.is_declared(),
            "state_policy": "New PRs open as draft unless the repro is verified; --draft-pr forces draft. Existing PRs keep their state.",
            // `ready` marks a draft PR ready once its head is the candidate (#20636).
            "publish_mode": homeboy::core::defaults::AgentTaskPublishMode::resolve(args.publish).as_str(),
            // Opt-in reviewer run before publication (#19588).
            "self_review": args.self_review.self_review.clone(),
        },
        "notification_resolution": homeboy::core::notification_route::current_resolution(),
    })
}

pub(super) fn preview_gate_contract_disclosure(
    validation: &crate::commands::agent_task::gate_contract::GateContractValidation,
    public_gates: &[String],
) -> Value {
    let mut entries = Vec::new();
    let mut private_deferred = 0usize;
    for gate in &validation.gates {
        if gate.status != "selection_deferred" {
            continue;
        }
        if !public_gates.iter().any(|public| public == &gate.command) {
            private_deferred += 1;
            continue;
        }
        entries.push(serde_json::json!({
            "kind": gate.kind,
            "status": gate.status,
            "filter_interpretation": gate.filter_interpretation,
            "filter": gate.filter,
            "selected_count": gate.selected_count,
            "selected_ids": gate.selected_ids,
            "validation": gate.validation,
        }));
    }
    serde_json::json!({
        "schema": "homeboy/cook-preview-gate-validation/v1",
        "deferred_public": entries,
        "deferred_private_count": private_deferred,
    })
}

pub(super) fn record_preview_phase(progress: &mut Vec<Value>, phase: &'static str) {
    let event = serde_json::json!({
        "event": "cook_preview_progress",
        "phase": phase,
    });
    eprintln!("{event}");
    progress.push(event);
}

pub(super) fn with_preview_heartbeat<T>(
    progress: &mut Vec<Value>,
    phase: &'static str,
    operation: impl FnOnce() -> T,
) -> T {
    struct StopHeartbeat(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for StopHeartbeat {
        fn drop(&mut self) {
            *self.0 .0.lock().expect("preview heartbeat state") = true;
            self.0 .1.notify_one();
        }
    }

    let state = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        let state_for_heartbeat = Arc::clone(&state);
        let events_for_heartbeat = Arc::clone(&events);
        scope.spawn(move || loop {
            // `operation` may finish before this thread first waits, so the
            // predicate, not only the notification, has to end the wait.
            let (done, _) = state_for_heartbeat
                .1
                .wait_timeout_while(
                    state_for_heartbeat
                        .0
                        .lock()
                        .expect("preview heartbeat state"),
                    PREVIEW_PROGRESS_HEARTBEAT,
                    |done| !*done,
                )
                .expect("preview heartbeat wait");
            if *done {
                break;
            }
            let event = serde_json::json!({
                "event": "cook_preview_heartbeat",
                "phase": phase,
                "elapsed_ms": started.elapsed().as_millis(),
            });
            eprintln!("{event}");
            events_for_heartbeat
                .lock()
                .expect("preview heartbeat events")
                .push(event);
        });

        let stop = StopHeartbeat(Arc::clone(&state));
        let result = operation();
        drop(stop);
        result
    });
    progress.extend(events.lock().expect("preview heartbeat events").drain(..));
    result
}

pub(super) const MAX_PREVIEW_REPLAY_ARGS: usize = 128;
pub(super) const MAX_PREVIEW_REPLAY_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub(super) struct PreviewReplayArgv {
    pub(super) argv: Vec<String>,
    pub(super) requires: Vec<String>,
}

pub(super) fn cook_preview_replay_argv(args: &AgentTaskCookArgs) -> PreviewReplayArgv {
    let process_argv = std::env::args().collect::<Vec<_>>();
    if process_argv
        .windows(2)
        .any(|parts| parts == ["agent-task", "cook"])
        && process_argv.iter().any(|part| part == "--preview")
    {
        let mut replay = std::iter::once("homeboy".to_string())
            .chain(
                process_argv
                    .into_iter()
                    .skip(1)
                    .filter(|part| part != "--preview"),
            )
            .collect::<Vec<_>>();
        rewrite_cook_identity_replay_argv(&mut replay, args);
        append_preview_lifecycle_replay_argv(&mut replay, args);
        append_prepared_base_replay_argv(&mut replay, args);
        return finalize_cook_preview_replay(replay, args);
    }

    finalize_cook_preview_replay(cook_replay_argv(args), args)
}

pub(super) fn finalize_cook_preview_replay(
    replay: impl IntoIterator<Item = String>,
    args: &AgentTaskCookArgs,
) -> PreviewReplayArgv {
    let mut replay = redact_preview_replay_argv(replay);
    if args
        .prompt_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.source == "stdin")
    {
        replay.requires.push(
            "replay requires the original non-empty prompt on stdin for `--prompt -`".to_string(),
        );
    }
    if homeboy::core::parsed_command_preflight::captured_result()
        .is_none_or(|result| result.placement.requested != homeboy_lab_contract::Placement::Local)
    {
        replay.requires.push(
            "runner placement admission is deferred; replay revalidates connected runner readiness before execution"
                .to_string(),
        );
    }
    replay
}

// Unit callers do not have the original process argv. Keep their fallback
// useful for embedding while the CLI path above preserves every supplied
// advanced flag exactly.
pub(crate) fn cook_replay_argv(args: &AgentTaskCookArgs) -> Vec<String> {
    let mut argv = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
    ];
    if let Some(prompt) = &args.dispatch.prompt {
        argv.extend(["--prompt".to_string(), prompt.clone()]);
    }
    if let Some(goal) = &args.goal {
        argv.extend(["--goal".to_string(), goal.clone()]);
    }
    if let Some(repo) = cook_replay_repository(args) {
        argv.extend(["--repo".to_string(), repo]);
    }
    for repo in args.dispatch.repo.linked() {
        argv.extend(["--repo".to_string(), repo.clone()]);
    }
    if let Some(component) = &args.component {
        argv.extend(["--component".to_string(), component.clone()]);
    }
    if let Some(cwd) = &args.dispatch.cwd {
        argv.extend(["--cwd".to_string(), cwd.clone()]);
    }
    if let Some(task_url) = &args.dispatch.task_url {
        argv.extend(["--task-url".to_string(), task_url.clone()]);
    }
    if let Some(backend) = &args.dispatch.backend {
        argv.extend(["--backend".to_string(), backend.clone()]);
    }
    if let Some(selector) = &args.dispatch.selector {
        argv.extend(["--selector".to_string(), selector.clone()]);
    }
    if let Some(model) = &args.dispatch.model {
        argv.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(run_id) = &args.dispatch.run_id {
        argv.extend(["--run-id".to_string(), run_id.clone()]);
    }
    if let Some(run_id) = &args.attempt_run_id {
        argv.extend(["--attempt-run-id".to_string(), run_id.clone()]);
    }
    if let Some(worktree) = &args.to_worktree {
        argv.extend(["--to-worktree".to_string(), worktree.clone()]);
    }
    for gate in &args.gates.verify {
        argv.extend(["--verify".to_string(), gate.clone()]);
    }
    if let Some(base) = &args.base {
        argv.extend(["--base".to_string(), base.clone()]);
    }
    append_prepared_base_replay_argv(&mut argv, args);
    if let Some(head) = &args.head {
        argv.extend(["--head".to_string(), head.clone()]);
    }
    if args.no_finalize {
        argv.push("--no-finalize".to_string());
    }
    if args.ship {
        argv.push("--ship".to_string());
    }
    if args.draft_pr {
        argv.push("--draft-pr".to_string());
    }
    if let Some(mode) = args.publish {
        argv.extend(["--publish".to_string(), mode.as_str().to_string()]);
    }
    if args.publish_incomplete_draft {
        argv.push("--publish-incomplete-draft".to_string());
    }
    if args.withhold_gate_output {
        argv.push("--withhold-gate-output".to_string());
    }
    if !args.moved_target.is_default() {
        argv.extend([
            "--moved-target".to_string(),
            args.moved_target.as_str().to_string(),
        ]);
    }
    argv
}

pub(super) fn append_prepared_base_replay_argv(argv: &mut Vec<String>, args: &AgentTaskCookArgs) {
    if let Some(sha) = &args.prepared_base_sha {
        let flag = "--prepared-base-sha";
        let mut index = 0;
        while index < argv.len() {
            if argv[index] == flag {
                if let Some(value) = argv.get_mut(index + 1) {
                    *value = sha.clone();
                    return;
                }
            } else if argv[index].starts_with("--prepared-base-sha=") {
                argv[index] = format!("{flag}={sha}");
                return;
            }
            index += 1;
        }
        argv.extend([flag.to_string(), sha.clone()]);
    }
}

pub(super) fn dispatch_command_for_cook(
    args: &AgentTaskCookArgs,
    dispatch: DispatchArgs,
) -> agent_task_dispatch_service::AgentTaskDispatchCommand {
    let mut command: agent_task_dispatch_service::AgentTaskDispatchCommand = dispatch.into();
    command.component = cook_component_id(args).map(str::to_string);
    command
}

pub(crate) fn rewrite_cook_identity_replay_argv(
    replay: &mut Vec<String>,
    args: &AgentTaskCookArgs,
) {
    let primary = cook_replay_repository(args);
    let mut saw_repo = false;
    let mut saw_component = false;
    let mut index = 0;
    while index < replay.len() {
        if replay[index] == "--provider-argv" {
            index += 2;
            continue;
        }
        // Only the first --repo is the primary identity; linked components
        // keep their declared selectors.
        if replay[index] == "--repo" {
            if let (false, Some(repo), Some(value)) =
                (saw_repo, primary.as_deref(), replay.get_mut(index + 1))
            {
                *value = repo.to_string();
                saw_repo = true;
            }
            index += 2;
            continue;
        }
        if !saw_repo && replay[index].starts_with("--repo=") {
            if let Some(repo) = primary.as_deref() {
                replay[index] = format!("--repo={repo}");
                saw_repo = true;
            }
        } else if replay[index] == "--component" {
            if let (Some(component), Some(value)) =
                (args.component.as_ref(), replay.get_mut(index + 1))
            {
                *value = component.clone();
                saw_component = true;
            }
            index += 2;
            continue;
        } else if replay[index].starts_with("--component=") {
            if let Some(component) = &args.component {
                replay[index] = format!("--component={component}");
                saw_component = true;
            }
        }
        index += 1;
    }
    if !saw_repo {
        if let Some(repo) = primary.as_deref() {
            replay.extend(["--repo".to_string(), repo.to_string()]);
        }
    }
    if !saw_component {
        if let Some(component) = &args.component {
            replay.extend(["--component".to_string(), component.clone()]);
        }
    }
}

pub(super) fn bind_cook_preview_lifecycle(args: &mut AgentTaskCookArgs) {
    args.requested_run_id = args.dispatch.run_id.clone();
    args.requested_attempt_run_id = args.attempt_run_id.clone();
    let requested_cook_id = args.requested_run_id.clone();
    let owner_run_ref = args.requested_attempt_run_id.clone().unwrap_or_else(|| {
        requested_cook_id.as_deref().map_or_else(
            || format!("agent-task-{}", uuid::Uuid::new_v4()),
            |cook_id| agent_task_lifecycle::cook_attempt_run_id(cook_id, 1),
        )
    });
    args.dispatch.run_id = Some(requested_cook_id.unwrap_or_else(|| owner_run_ref.clone()));
    args.attempt_run_id = Some(owner_run_ref);
}

pub(super) fn preview_replay_has_flag(argv: &[String], flag: &str) -> bool {
    argv.iter()
        .any(|argument| argument == flag || argument.starts_with(&format!("{flag}=")))
}

pub(super) fn append_preview_lifecycle_replay_argv(
    argv: &mut Vec<String>,
    args: &AgentTaskCookArgs,
) {
    for (flag, value) in [
        ("--run-id", args.requested_run_id.as_ref()),
        ("--attempt-run-id", args.requested_attempt_run_id.as_ref()),
    ] {
        let Some(value) = value else {
            continue;
        };
        if preview_replay_has_flag(argv, flag) {
            continue;
        }
        argv.extend([flag.to_string(), value.clone()]);
    }
}

pub(super) fn redact_preview_replay_argv(
    argv: impl IntoIterator<Item = String>,
) -> PreviewReplayArgv {
    let (units, mut requires) = clap_replay_units(argv.into_iter().collect());
    let mut replay = Vec::new();
    let mut bytes = 0;
    for unit in units {
        let unit_bytes = unit.iter().map(String::len).sum::<usize>();
        if replay.len() + unit.len() > MAX_PREVIEW_REPLAY_ARGS
            || bytes + unit_bytes > MAX_PREVIEW_REPLAY_BYTES
        {
            requires.push("replay was truncated at the safety budget; re-add omitted complete flag/value units from the original command".to_string());
            break;
        }
        let (unit, requirement) = redact_replay_unit(unit);
        replay.extend(unit);
        bytes += unit_bytes;
        if let Some(requirement) = requirement {
            requires.push(requirement);
        }
    }
    PreviewReplayArgv {
        argv: replay,
        requires,
    }
}

pub(super) fn primary_cook_replacement_argv(
    args: &AgentTaskCookArgs,
    component: &str,
) -> Vec<String> {
    let process_argv = std::env::args().collect::<Vec<_>>();
    let argv = if process_argv
        .windows(2)
        .any(|pair| pair == ["agent-task", "cook"])
    {
        std::iter::once("homeboy".to_string())
            .chain(process_argv.into_iter().skip(1))
            .collect()
    } else {
        cook_replay_argv(args)
    };
    let (units, _) = cook_replay_units(argv, false);
    let mut saw_repo = false;
    let mut replay = Vec::new();
    for unit in units {
        let flag = unit[0].split('=').next().unwrap_or_default();
        match flag {
            "--cwd" => continue,
            "--repo" if !saw_repo => {
                replay.extend(["--repo".to_string(), component.to_string()]);
                saw_repo = true;
            }
            _ => replay.extend(redact_replay_unit(unit).0),
        }
    }
    if !saw_repo {
        replay.extend(["--repo".to_string(), component.to_string()]);
    }
    replay.extend(["--head".to_string(), "<branch>".to_string()]);
    replay
}

pub(super) fn clap_replay_units(argv: Vec<String>) -> (Vec<Vec<String>>, Vec<String>) {
    cook_replay_units(argv, true)
}

fn cook_replay_units(
    argv: Vec<String>,
    omit_preview_flags: bool,
) -> (Vec<Vec<String>>, Vec<String>) {
    let value_flags = cook_value_flags();
    let mut units = Vec::new();
    let mut requires = Vec::new();
    let mut index = 0;
    while index < argv.len() {
        let value = &argv[index];
        if omit_preview_flags && value == "--preview" {
            index += 1;
        } else if let Some((_flag, _)) = value.split_once('=') {
            units.push(vec![value.clone()]);
            index += 1;
        } else if value_flags.contains(value) {
            if let Some(next) = argv
                .get(index + 1)
                .filter(|next| !omit_preview_flags || !next.starts_with("--"))
            {
                units.push(vec![value.clone(), next.clone()]);
                index += 2;
            } else {
                requires.push(format!("{value} was omitted because its value is absent; provide the original value before replaying"));
                index += 1;
            }
        } else {
            units.push(vec![value.clone()]);
            index += 1;
        }
    }
    (units, requires)
}

pub(super) fn cook_value_flags() -> std::collections::BTreeSet<String> {
    let command = crate::cli_surface::Cli::command_with_scoped_lab_args();
    let mut flags = std::collections::BTreeSet::new();
    let agent_task = command
        .find_subcommand("agent-task")
        .expect("agent-task command exists in generated Clap metadata");
    let cook = agent_task
        .find_subcommand("cook")
        .expect("Cook command exists in generated Clap metadata");
    for command in [&command, agent_task, cook] {
        for arg in command
            .get_arguments()
            .filter(|arg| arg.get_action().takes_values())
        {
            if let Some(flag) = arg.get_long() {
                flags.insert(format!("--{flag}"));
            }
            if let Some(aliases) = arg.get_all_aliases() {
                flags.extend(aliases.into_iter().map(|alias| format!("--{alias}")));
            }
        }
    }
    flags
}

pub(super) fn redact_replay_unit(unit: Vec<String>) -> (Vec<String>, Option<String>) {
    let flag = unit
        .first()
        .map(String::as_str)
        .unwrap_or_default()
        .split('=')
        .next()
        .unwrap_or_default();
    let sensitive = flag == "--private-verify"
        || flag == "--private-verify-file"
        || flag == "--gate-env"
        || flag == "--runner-env"
        || flag == "--lab-env-json"
        || matches!(
            flag,
            "--provider-config" | "--provider-argv" | "--client-context" | "--secret-env"
        );
    if !sensitive {
        return (unit, None);
    }
    let placeholder = if flag == "--gate-env" {
        "REDACTED=<redacted:--gate-env>".to_string()
    } else {
        format!("<redacted:{flag}>")
    };
    let replay = if unit.len() == 2 {
        vec![flag.to_string(), placeholder]
    } else {
        vec![format!("{flag}={placeholder}")]
    };
    (replay, Some(format!("{flag} was redacted; replace its parseable placeholder with the original value before replaying")))
}

pub(super) fn preview_placement_policy_with_admission(
    replay_args: &[String],
    preflight: Option<&ParsedCommandPreflightResult>,
) -> Value {
    let mut policy = preview_placement_policy(replay_args, preflight);
    if let Some(result) = preflight {
        apply_resolved_placement(&mut policy, result);
    }
    if policy["requested"] == "local" {
        return policy;
    }
    let decision = preflight
        .map(crate::commands::infra::route::cook_admission_decision)
        .unwrap_or_else(crate::commands::infra::route::CookAdmissionDecision::unchecked);
    policy["admission"] = render_cook_admission(decision);
    policy
}

pub(super) fn render_cook_admission(
    decision: crate::commands::infra::route::CookAdmissionDecision,
) -> Value {
    use crate::commands::infra::route::CookAdmissionDecision;
    let mut admission = serde_json::json!({
        "schema": "homeboy/cook-preview-placement-admission/v1",
        "revalidate_before_execution": true,
        "blockers": [],
    });
    match decision {
        CookAdmissionDecision::Admitted => admission["state"] = serde_json::json!("admissible"),
        CookAdmissionDecision::Blocked {
            reason,
            next_action,
        } => {
            admission["state"] = serde_json::json!("blocked");
            admission["blockers"] = serde_json::json!([reason]);
            admission["remaining_blocker"] = serde_json::json!(reason);
            admission["replay_prerequisite"] = serde_json::json!(reason);
            if let Some(action) = next_action {
                admission["next_action"] = serde_json::json!(action);
            }
        }
        CookAdmissionDecision::Indeterminate {
            reason,
            next_action,
        } => {
            admission["state"] = serde_json::json!("indeterminate");
            admission["deferred_to"] = serde_json::json!("execution_placement_admission");
            admission["reason"] = serde_json::json!(reason);
            admission["replay_prerequisite"] = serde_json::json!(reason);
            admission["next_action"] = serde_json::json!(next_action);
        }
    }
    // Report only an existing daemon: reading status opens the observation
    // store, and preview admission must not create state.
    let daemon_exists = homeboy::core::paths::daemon_state_file().is_ok_and(|path| path.exists());
    if daemon_exists {
        if let Ok(status) = homeboy::core::daemon::read_status() {
            admission["daemon"] = status.admission_report();
        }
    }
    admission
}

/// Merge the already-resolved placement decision into preview's placement
/// projection.
///
/// This process already ran the same Lab-readiness resolution that a real
/// dispatch would use — `parsed_command_preflight::capture_result` completes
/// once, before any command (preview included) executes — so surfacing it
/// here costs no additional live I/O. Preview otherwise reported only the
/// *requested* placement, which silently diverged from what actually ran
/// whenever `auto`/`lab-or-local` degraded to local execution (#14729).
fn apply_resolved_placement(policy: &mut Value, result: &ParsedCommandPreflightResult) {
    let directive = &result.placement;
    // An explicit Lab Cook never runs on the controller: with no ready runner
    // it queues for one, so its gates and credentials stay runner-owned.
    let selected = if directive.requested == homeboy_lab_contract::Placement::Lab {
        "lab"
    } else {
        match directive.selected {
            homeboy_lab_contract::EffectiveExecutionPlacement::Local => "local",
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab => "lab",
        }
    };
    policy["selected"] = serde_json::json!(selected);
    if let Some(runner) = directive.runner.as_ref() {
        policy["selected_runner"] = serde_json::json!(runner.runner_id);
    }
    if let Some(reason) = directive.fallback.reason.as_deref() {
        policy["fallback_reason"] = serde_json::json!(reason);
    }
}

fn preview_placement_policy(
    argv: &[String],
    preflight: Option<&ParsedCommandPreflightResult>,
) -> Value {
    let argv = crate::command_capability::homeboy_owned_args(argv);
    let placement = preflight
        .map(|result| cli_placement_str(result.placement.requested))
        .unwrap_or("auto");
    let runner = preflight.and_then(|result| match &result.input.runner {
        homeboy::core::parsed_command_preflight::RunnerIntent::Explicit(id) => Some(id),
        _ => None,
    });
    serde_json::json!({
        "requested": placement,
        "runner": runner,
        "detach_after_handoff": !argv.iter().take_while(|value| value.as_str() != "--").any(|value| value == "--wait"),
        "route_executed": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phase that finishes before its heartbeat thread first waits must not
    /// be held until the next heartbeat is due.
    #[test]
    fn a_finished_preview_phase_does_not_wait_for_a_heartbeat() {
        for _ in 0..20 {
            let started = std::time::Instant::now();
            let mut progress = Vec::new();
            with_preview_heartbeat(&mut progress, "destination_resolution", || {});
            assert!(started.elapsed() < PREVIEW_PROGRESS_HEARTBEAT);
        }
    }
}
