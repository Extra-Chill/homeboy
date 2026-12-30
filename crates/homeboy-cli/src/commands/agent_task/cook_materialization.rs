//! Cook's Git transfer budget, shared by preview and live admission.

use homeboy::core::parsed_command_preflight::{
    DeferredWorkloadDecision, FallbackDirective, ParsedCommandPreflightResult,
    ResourceAdmissionDecision, ResourceAdmissionEvidence, ResourceAdmissionRequirement,
    ResourceHeat, RunnerIntent,
};
use homeboy::core::{Error, Result};
use homeboy_lab_contract::{EffectiveExecutionPlacement, ExecutionPlacementRequirement};
use homeboy_lab_runner::CookMaterializationEstimate;

use super::AgentTaskCookArgs;

const TRANSFER_BUDGET_SECONDS: u64 = 180;

pub(super) fn estimate(
    args: &AgentTaskCookArgs,
    repository: Option<&super::run::ResolvedCookRepository>,
    runner: &str,
) -> Result<CookMaterializationEstimate> {
    let source = args
        .dispatch
        .workspace
        .as_deref()
        .or(args.to_worktree.as_deref())
        .and_then(|value| {
            super::run_repository::cook_workspace_path(value)
                .ok()
                .flatten()
        })
        .filter(|path| path.is_dir())
        .or_else(|| {
            repository
                .filter(|_| args.dispatch.cwd.is_none())
                .map(|repository| std::path::PathBuf::from(&repository.component.local_path))
        })
        .or_else(|| super::run_preview::cook_gate_preflight_workspace(args).ok())
        .ok_or_else(|| {
            Error::validation_missing_argument(vec!["local Cook source checkout".into()])
        })?;
    homeboy_lab_runner::estimate_cook_materialization(
        runner,
        &source,
        args.prepared_base_sha.as_deref().or(args.base.as_deref()),
    )
}

fn local_admission(evidence: ResourceAdmissionEvidence) -> ResourceAdmissionDecision {
    homeboy::core::parsed_command_preflight::evaluate_resource_admission(
        &ResourceAdmissionRequirement::Required {
            label: "agent-task cook".into(),
            engages_at: ResourceHeat::Warm,
        },
        evidence,
    )
}

pub(super) fn budget_reason(cost: &CookMaterializationEstimate) -> Option<String> {
    let seconds = cost.estimated_seconds?;
    let bytes = cost.estimated_bytes?;
    (seconds > TRANSFER_BUDGET_SECONDS).then(|| {
        format!(
            "Lab runner `{}` would need about {} bytes ({} s, over the {} s Cook transfer budget); use --placement lab to accept this cost",
            cost.runner, bytes, seconds, TRANSFER_BUDGET_SECONDS,
        )
    })
}

pub(super) fn apply_budget(
    preflight: &mut ParsedCommandPreflightResult,
    cost: &CookMaterializationEstimate,
    local_admission: ResourceAdmissionDecision,
) -> Result<()> {
    if preflight.placement.requested != homeboy::cli_surface::Placement::Auto {
        return Ok(());
    }
    let Some(reason) = budget_reason(cost) else {
        return Ok(());
    };
    if !matches!(preflight.input.runner, RunnerIntent::Default)
        || preflight.local_execution_denial.is_some()
        || matches!(local_admission, ResourceAdmissionDecision::Rejected { .. })
    {
        let mut error = Error::validation_invalid_argument(
            "placement",
            format!("{reason}; local execution is not admissible"),
            None,
            None,
        );
        error.details["materialization_estimate"] = serde_json::json!(cost);
        return Err(error);
    }
    preflight.placement.required = ExecutionPlacementRequirement::Either;
    preflight.placement.selected = EffectiveExecutionPlacement::Local;
    preflight.placement.fallback.local_allowed = true;
    preflight.placement.runner = None;
    preflight.placement.fallback.reason = Some(format!("{reason}; selecting local"));
    preflight.selected_runner_id = None;
    preflight.generic_route_runner_id = None;
    preflight.resource_admission = local_admission;
    preflight.deferred_workload = DeferredWorkloadDecision::NotApplicable;
    preflight.fallback = FallbackDirective::LocalAllowed;
    if let Some(policy) = &mut preflight.resource_policy {
        policy.runner_selection.runner_id = None;
        policy.runner_selection.reason = "cook_materialization_budget".into();
    }
    Ok(())
}

pub(crate) fn observe_local_admission() -> ResourceAdmissionDecision {
    let evidence = crate::commands::resources::run_preflight()
        .map(|(resources, _)| {
            crate::commands::utils::resource_policy::resource_admission_evidence(&resources)
        })
        .unwrap_or(ResourceAdmissionEvidence::Unavailable);
    local_admission(evidence)
}

pub(crate) fn apply_live_budget(
    cli: &crate::cli_surface::Cli,
    preflight: &mut ParsedCommandPreflightResult,
    local_admission: impl FnOnce() -> ResourceAdmissionDecision,
) -> Result<()> {
    let crate::cli_surface::Commands::AgentTask(super::AgentTaskArgs {
        command: super::AgentTaskCommand::Cook(args),
    }) = &cli.command
    else {
        return Ok(());
    };
    if args.preview
        || args.dispatch.core.queue_only
        || cli.placement != homeboy::cli_surface::Placement::Auto
        || crate::commands::utils::resource_policy::is_managed_runner_placement_context()
    {
        return Ok(());
    }
    if let Some(runner) = preflight.placement.runner.as_ref() {
        let mut args = args.as_ref().clone();
        if let Ok(cost) = super::run_repository::resolve_cook_repository(&mut args)
            .and_then(|repository| estimate(&args, repository.as_ref(), &runner.runner_id))
        {
            if budget_reason(&cost).is_some() {
                apply_budget(preflight, &cost, local_admission())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn lab_preflight() -> ParsedCommandPreflightResult {
        let cli = crate::cli_surface::Cli::parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "fixture",
            "--verify",
            "true",
        ]);
        let argv = vec!["homeboy".into()];
        let input =
            crate::commands::utils::resource_policy::parsed_command_preflight_input(&cli, &argv);
        let directive = crate::cli_runtime::placement_directive(&cli, Some("fixture-lab"), false);
        ParsedCommandPreflightResult::new(
            argv,
            input,
            None,
            None,
            DeferredWorkloadDecision::NotApplicable,
            FallbackDirective::None,
            directive,
            Some("fixture-lab".into()),
        )
    }

    #[test]
    fn unknown_transfer_estimate_keeps_lab_placement() {
        let cost = CookMaterializationEstimate {
            runner: "fixture-lab".into(),
            base_sha: Some("a".repeat(40)),
            base_cached: None,
            origin_advertises_base: None,
            transfer: "unknown",
            estimated_bytes: None,
            estimated_seconds: None,
            reason: Some("runner_inventory_unavailable: fixture probe failed".into()),
            bytes_per_second: 1_000_000,
            throughput_source: "baseline",
        };
        for local_denial in [None, Some("fixture host policy".into())] {
            let mut preflight = lab_preflight();
            preflight.local_execution_denial = local_denial;
            apply_budget(&mut preflight, &cost, ResourceAdmissionDecision::Admitted).unwrap();
            assert_eq!(
                preflight.placement.selected,
                EffectiveExecutionPlacement::Lab
            );
            assert_eq!(preflight.selected_runner_id.as_deref(), Some("fixture-lab"));
            assert!(preflight.placement.runner.is_some());
        }
    }

    #[test]
    fn cook_transfer_budget_prefers_local_for_cold_closure_and_lab_for_warm_cache() {
        let original = lab_preflight();
        let mut cold = CookMaterializationEstimate {
            runner: "fixture-lab".into(),
            base_sha: Some("a".repeat(40)),
            base_cached: Some(false),
            origin_advertises_base: Some(false),
            transfer: "bundle",
            estimated_bytes: Some(3_000_000_000),
            estimated_seconds: Some(3_000),
            reason: None,
            bytes_per_second: 1_000_000,
            throughput_source: "baseline",
        };
        let mut fallback = original.clone();
        apply_budget(&mut fallback, &cold, ResourceAdmissionDecision::Admitted).unwrap();
        assert_eq!(
            fallback.placement.selected,
            EffectiveExecutionPlacement::Local
        );
        assert!(fallback.selected_runner_id.is_none());
        let reason = fallback.placement.fallback.reason.unwrap();
        assert!(reason.contains("3000000000 bytes (3000 s"));
        assert!(reason.contains("--placement lab"));

        let mut denied = original.clone();
        denied.local_execution_denial = Some("fixture host policy".into());
        let error =
            apply_budget(&mut denied, &cold, ResourceAdmissionDecision::Admitted).unwrap_err();
        assert_eq!(
            error.details["materialization_estimate"]["estimated_bytes"],
            3_000_000_000_u64
        );

        let mut explicit = original.clone();
        explicit.placement.requested = homeboy::cli_surface::Placement::Lab;
        apply_budget(&mut explicit, &cold, ResourceAdmissionDecision::Admitted).unwrap();
        assert_eq!(
            explicit.placement.selected,
            EffectiveExecutionPlacement::Lab
        );

        let mut warm = original;
        cold.base_cached = Some(true);
        cold.transfer = "runner_cache";
        cold.estimated_bytes = Some(0);
        cold.estimated_seconds = Some(0);
        apply_budget(&mut warm, &cold, ResourceAdmissionDecision::Admitted).unwrap();
        assert_eq!(warm.placement.selected, EffectiveExecutionPlacement::Lab);
        assert_eq!(warm.selected_runner_id.as_deref(), Some("fixture-lab"));
    }
}
