//! Read-only projection of setup scheduled around a Cook's gates and provider.

use std::path::Path;

use homeboy_core::deps::{self, DependencySetupCommand};
use homeboy_core::Result;
use serde::Serialize;

use crate::agent_task_gate::{self, VerifyGateOptions};

#[derive(Debug, Serialize)]
pub struct CookDependencySetupStep {
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(flatten)]
    pub command: DependencySetupCommand,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// Inspect the resolved repository using the planners behind local workspace
/// hydration, Lab staging, and the gate runner. Cache hits, retries and future
/// changes to the candidate tree are only knowable at execution time.
pub fn plan_cook_dependency_setup(
    workspace: &Path,
    gates: &VerifyGateOptions,
    lab_attempt: bool,
) -> Result<Vec<CookDependencySetupStep>> {
    let root = deps::dependency_install_workspace_root(workspace)?;
    let mut gates = gates.clone();
    gates.include_repro_in_candidate_gates();
    let environment = &gates.gate_environment;
    let component = environment.admitted_component_id.as_deref();
    let mut steps = Vec::new();
    let mut add = |stage, enabled: bool, commands: Vec<DependencySetupCommand>| {
        steps.extend(commands.into_iter().map(|command| CookDependencySetupStep {
            stage,
            component: component.map(homeboy_core::redaction::redact_string),
            command,
            status: if enabled { "planned" } else { "skipped" },
            reason: (!enabled).then_some("--skip-deps-hydration"),
        }));
    };
    let gate_steps = |commands: &[String], local_setup| -> Result<Vec<DependencySetupCommand>> {
        let mut planned = Vec::new();
        if environment.lab_runner.is_none() && local_setup {
            planned.extend(agent_task_gate::plan_gate_dependency_setup(
                &root,
                environment,
                Some(commands),
            )?);
        }
        // A Lab request hydrates only for its own gate's argv, not the union
        // of all gates, even when several gates use the same runner.
        for command in commands {
            if environment.lab_runner.is_some()
                || agent_task_gate::placement::declared_runner(command)?.is_some()
            {
                planned.extend(agent_task_gate::plan_gate_dependency_setup(
                    &root,
                    environment,
                    Some(std::slice::from_ref(command)),
                )?);
            }
        }
        Ok(planned)
    };
    if super::cook_baseline::has_base_gates(&gates) {
        let commands: Vec<_> = super::cook_baseline::base_admission_commands(&gates)
            .cloned()
            .collect();
        let mut planned = gate_steps(&commands, true)?;
        if let Some(argv) = gates
            .test_execution_plan
            .as_ref()
            .and_then(|plan| plan.declared_command().ok())
        {
            planned.extend(gate_steps(&[argv.join(" ")], false)?);
        }
        add(
            "baseline_gate_admission",
            environment.hydrate_dependencies,
            planned,
        );
    }
    if !gates.repro.is_empty() {
        add(
            "repro.gate_setup",
            environment.hydrate_dependencies,
            gate_steps(&gates.repro, true)?,
        );
    }
    if lab_attempt {
        let scopes = gates.dependency_scopes(&root);
        let planned = deps::select_dependency_install_steps_for_scopes(
            deps::dependency_install_plan_for_component(&root, component)?,
            scopes.as_deref(),
        );
        add(
            "hydration",
            gates.hydrate_dependencies,
            planned
                .into_iter()
                .flat_map(|step| {
                    let cwd = root.join(&step.workspace_relative_root);
                    let command = DependencySetupCommand::new(
                        &step.provider_id,
                        "install",
                        &step.invocation.display_argv(),
                        &cwd,
                        &root,
                    );
                    std::iter::once(command).chain(step.after_restore.map(|argv| {
                        DependencySetupCommand::new(
                            &step.provider_id,
                            "after_restore",
                            &argv,
                            &cwd,
                            &root,
                        )
                    }))
                })
                .collect(),
        );
    } else {
        // Local attempt setup initializes submodules even with package installs disabled.
        add(
            "hydration",
            true,
            deps::plan_git_submodule_setup(&root, Some(&root))?,
        );
        let mut attempt_environment = environment.clone();
        attempt_environment.component_cwd = None;
        add(
            "hydration",
            gates.hydrate_dependencies,
            agent_task_gate::plan_gate_dependency_setup(&root, &attempt_environment, None)?,
        );
    }
    let commands = crate::agent_task_promotion::promotion_gate_commands(&gates);
    if !commands.is_empty() {
        if environment.lab_runner.is_none() {
            add(
                "promotion.gate_setup",
                gates.hydrate_dependencies,
                deps::plan_git_submodule_setup(&root, None)?,
            );
        }
        add(
            "promotion.gate_setup",
            environment.hydrate_dependencies,
            gate_steps(&commands, true)?,
        );
    }
    if environment.hydrate_rust_cache && !commands.is_empty() {
        add(
            "gate.rust_cache",
            gates.hydrate_dependencies,
            agent_task_gate::plan_rust_cache_setup(&root),
        );
    }
    Ok(steps)
}
