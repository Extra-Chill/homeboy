//! Read-only projection of setup scheduled around a Cook's gates and provider.

use std::collections::HashSet;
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

/// Inspect the available checkout once, not once per stage and gate. Runtime
/// checkouts may differ from this tree and from one another; the plan lists
/// dependency requirements, not a prediction of cache hits or install counts.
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
    if !lab_attempt {
        // Local attempt setup initializes submodules even with installs disabled.
        add(
            "hydration",
            true,
            deps::plan_git_submodule_setup(&root, Some(&root))?,
        );
    }
    let commands = crate::agent_task_promotion::promotion_gate_commands(&gates);
    // Local attempts and typed test plans need all dependency roots. For Lab
    // attempts scoped by command gates, visit the union of their roots.
    let scoped_commands =
        (lab_attempt && gates.test_execution_plan.is_none() && !commands.is_empty())
            .then_some(commands.as_slice());
    let on_lab = lab_attempt || gates.uses_lab_preflight()?;
    let mut seen = HashSet::new();
    let mut installs =
        agent_task_gate::plan_gate_dependency_setup(&root, environment, scoped_commands, on_lab)?;
    installs.retain(|command| {
        seen.insert((
            command.cwd.clone(),
            command.provider_id.clone(),
            command.action,
        ))
    });
    add("hydration", gates.hydrate_dependencies, installs);
    if environment.hydrate_rust_cache && !commands.is_empty() {
        add(
            "gate.rust_cache",
            gates.hydrate_dependencies,
            agent_task_gate::plan_rust_cache_setup(&root),
        );
    }
    Ok(steps)
}
