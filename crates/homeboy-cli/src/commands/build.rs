use clap::Args;
use homeboy::core::component;
use homeboy::core::engine::execution_context::{self, ResolveOptions};
use homeboy::core::project;
use homeboy::core::scope::{self, Scope};
use homeboy_core::extension::build;
use homeboy_extension_contract::ExtensionCapability;

use crate::commands::source_command::resolve_ci_job_for_command;
use crate::commands::utils::args::{ChangedSinceArgs, ExtensionOverrideArgs, ScopeArgs};
use crate::commands::utils::resolve::resolve_project_components;
use crate::commands::CmdResult;

#[derive(Args)]
pub struct BuildArgs {
    /// JSON input spec for bulk operations: {"componentIds": ["id1", "id2"]}
    #[arg(long)]
    pub json: Option<String>,

    /// Target ID: component ID or project ID (when using --all)
    pub target_id: Option<String>,

    /// Additional component IDs (enables project/component order detection)
    pub component_ids: Vec<String>,

    /// Build all components in the project
    #[arg(long)]
    pub all: bool,

    // Entity selection. `--path` keeps its historical build meaning — override
    // local_path for this build (a workspace clone or temp checkout) — so it
    // still composes with the positional target and CWD discovery below. The
    // registry selectors (--component/--project/--rig/--workspace) are
    // resolved through the shared scope resolver instead.
    #[command(flatten)]
    pub scope: ScopeArgs,

    #[command(flatten)]
    pub extension_override: ExtensionOverrideArgs,

    /// Apply environment from an extension-declared CI build job
    #[arg(long, conflicts_with_all = ["json", "all", "component_ids"])]
    pub ci_job: Option<String>,

    // Ask the build provider to resolve the build scope from files changed
    // since a git ref. Declared once in the shared changed-scope group so
    // `build --changed-since` cannot drift from the other five commands
    // that speak the same contract (#11140).
    #[command(flatten)]
    pub changed: ChangedSinceArgs,
}

pub fn run(args: BuildArgs) -> CmdResult<build::BuildResult> {
    use homeboy_core::observation::{ActiveObservation, NewRunRecordBuilder, RunStatus};
    use homeboy_engine_primitives::phase_timing::PhaseTimer;

    let mut record = NewRunRecordBuilder::new("build")
        .command("homeboy review build")
        .current_homeboy_version();
    if !args.all && args.json.is_none() && args.component_ids.is_empty() {
        if let Some(target) = &args.target_id {
            record = record.component_id(target);
        }
    }
    let observation = ActiveObservation::start_best_effort(record.build());
    let result = PhaseTimer::current().time_with_outcome(
        "build.workflow",
        || run_inner(args),
        |(_, code)| *code != 0,
    );
    if let Some(observation) = observation {
        let status = match &result {
            Ok((_, 0)) => RunStatus::Pass,
            Ok(_) => RunStatus::Fail,
            Err(_) => RunStatus::Error,
        };
        observation.finish(status, None);
    }
    result
}

fn run_inner(args: BuildArgs) -> CmdResult<build::BuildResult> {
    if args.ci_job.is_some() || !args.extension_override.extensions.is_empty() {
        if args
            .scope
            .selection()
            .is_some_and(|scope| !matches!(scope, Scope::Path { .. }))
        {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "build",
                "--ci-job and --extension require a single positional or path target",
                None,
                None,
            ));
        }
        let mut ctx = execution_context::resolve(&ResolveOptions {
            component_id: args.target_id,
            path_override: args.scope.path,
            extension_overrides: args.extension_override.extensions,
            ..ResolveOptions::default()
        })?;
        let job = resolve_ci_job_for_command(args.ci_job.as_deref(), &ctx.component, "build")?;
        ctx.component
            .env
            .extend(homeboy::core::ci_profile::ci_job_env(job.as_ref()));
        return build::run_component_with_changed_since(
            &ctx.component,
            args.changed.changed_since(),
        );
    }
    // Priority: --json > --all with project > positional args

    // Shared tail: every multi-component build path dispatches the resolved
    // component records through the same changed-since runner with the same
    // `--changed-since` argument, so funnel them through one helper.
    let run_components = |components: &[component::Component]| {
        build::run_components_with_changed_since(components, args.changed.changed_since())
    };

    // JSON takes precedence
    if let Some(ref json) = args.json {
        return build::run(json);
    }

    // An explicit registry selector resolves through the shared scope
    // resolver. `Scope::Path` is deliberately excluded: `--path` on build is a
    // local_path override for the positional/CWD paths below, not a standalone
    // entity selector, and rerouting it here would change what `--path` means.
    match args.scope.selection() {
        None | Some(Scope::Path { .. }) => {}
        Some(selected) => {
            let components = scope::resolve_scope_component_records(&selected)?;
            return run_components(&components);
        }
    }

    // No target_id: try CWD auto-discovery (registered component or homeboy.json)
    if args.target_id.is_none() && args.component_ids.is_empty() && !args.all {
        let ctx = execution_context::resolve(&ResolveOptions::with_capability(
            // Use empty string for CWD auto-discovery — resolve_effective handles this
            component::resolve(None)?.id.as_str(),
            args.scope.path.clone(),
            ExtensionCapability::Build,
            Vec::new(),
        ))?;
        return build::run_component_with_changed_since(
            &ctx.component,
            args.changed.changed_since(),
        );
    }

    let target_id = args.target_id.as_ref().ok_or_else(|| {
        homeboy::core::Error::validation_invalid_argument(
            "input",
            "Provide component ID, project ID with --all, or JSON spec",
            None,
            Some(vec![
                "Build a single component: homeboy review build <component-id>".to_string(),
                "Build all project components: homeboy review build <project-id> --all".to_string(),
            ]),
        )
    })?;

    // --all mode: build all components in project
    if args.all {
        let proj = project::load(target_id).map_err(|e| {
            homeboy::core::Error::validation_invalid_argument(
                "project_id",
                format!("'{}' is not a valid project ID", target_id),
                None,
                Some(vec![
                    format!("Error: {}", e),
                    "Use --all only with a project ID: homeboy review build <project-id> --all"
                        .to_string(),
                ]),
            )
        })?;

        if proj.components.is_empty() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "project_id",
                format!("Project '{}' has no components configured", target_id),
                None,
                Some(vec![format!(
                    "Add components: homeboy project components add {} <component-id> or attach a repo: homeboy project components attach-path {} <component-id> <path>",
                    target_id,
                    target_id
                )]),
            ));
        }

        let components =
            scope::resolve_scope_component_records(&Scope::Project(target_id.clone()))?;
        return run_components(&components);
    }

    // Multiple positional args: use shared resolver
    if !args.component_ids.is_empty() {
        let (project_id, component_ids) =
            resolve_project_components(target_id, &args.component_ids)?;

        // Validate all components belong to this project
        let proj = project::load(&project_id)?;
        let invalid: Vec<_> = component_ids
            .iter()
            .filter(|c| !project::has_component(&proj, c))
            .collect();

        if !invalid.is_empty() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "component_ids",
                format!(
                    "Components not in project '{}': {}",
                    project_id,
                    invalid
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None,
                Some(vec![format!(
                    "Project components: {}",
                    project::project_component_ids(&proj).join(", ")
                )]),
            ));
        }

        let project_components =
            scope::resolve_scope_component_records(&Scope::Project(project_id.clone()))?;
        let components: Vec<_> = component_ids
            .iter()
            .filter_map(|id| {
                project_components
                    .iter()
                    .find(|component| component.id == *id)
                    .cloned()
            })
            .collect();

        return run_components(&components);
    }

    // Single target_id: treat as component ID
    if let Some(ref path) = args.scope.path {
        build::run_with_path_changed_since(target_id, path, args.changed.changed_since())
    } else {
        build::run_changed_since(target_id, args.changed.changed_since())
    }
}
