mod recover_effects;
mod report;

use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use std::collections::BTreeMap;

use homeboy_deploy::{
    self as deploy, ComponentDeployResult, DeployConfig, DeploySummary, DeployTarget,
};

/// Operator-facing spelling of `homeboy_deploy::DeployTarget`.
///
/// The deploy crate owns the concept and carries no CLI dependency, so the
/// clap surface lives here and maps onto it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum DeployTargetArg {
    /// Deploy the build artifact to the project's remote path.
    Server,
    /// Deploy through the component's declared deployment provider.
    Provider,
}

impl From<DeployTargetArg> for DeployTarget {
    fn from(value: DeployTargetArg) -> Self {
        match value {
            DeployTargetArg::Server => DeployTarget::Server,
            DeployTargetArg::Provider => DeployTarget::Provider,
        }
    }
}

use super::utils::resolve::{infer_project_for_components, resolve_project_components};
use super::utils::response::{CommandActionableMetadata, CommandNextAction, CommandNextActionKind};
use super::CmdResult;

const DEPLOY_RECIPES: &[&str] = &[
    "Deploy single component: homeboy deploy <component-id>",
    "Deploy all in project: homeboy deploy <project-id> --all",
    "Flag style: homeboy deploy --project <project> --component <component>",
    "Bulk JSON array: homeboy deploy --project <project> --json '[\"component-a\",\"component-b\"]'",
    "Bulk JSON object: homeboy deploy --project <project> --json '{\"component_ids\":[\"component-a\",\"component-b\"]}'",
];

#[derive(Subcommand)]
pub enum DeployCommand {
    /// Reconcile an ambiguous deployment-provider effect using authoritative evidence
    RecoverEffects(recover_effects::RecoverEffectsArgs),
    /// Deliver one deploy-completion report built from deploy result files
    Report(report::DeployReportArgs),
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct DeployArgs {
    #[command(subcommand)]
    pub command: Option<DeployCommand>,
    /// Target ID: project ID or component ID (order is auto-detected)
    pub target_id: Option<String>,
    /// Additional component IDs (enables project/component order detection)
    pub component_ids: Vec<String>,
    /// Explicit project ID (takes precedence over positional detection)
    #[arg(long, short = 'p')]
    pub project: Option<String>,
    /// Explicit component IDs (takes precedence over positional)
    #[arg(long, short = 'c')]
    pub component: Option<Vec<String>>,
    /// JSON input spec for bulk operations (array or {"component_ids": [...]})
    #[arg(long)]
    pub json: Option<String>,
    /// Deploy all configured components
    #[arg(long)]
    pub all: bool,
    /// Deploy only components whose local version differs from deployed remote
    #[arg(long)]
    pub outdated: bool,
    /// Deploy only components whose local checkout is behind upstream
    #[arg(long, conflicts_with = "outdated")]
    pub behind_upstream: bool,
    /// Preview what would be deployed without executing
    #[arg(long)]
    pub dry_run: bool,
    /// Build and export packages without checking the install route (requires --dry-run --outdated --ref)
    #[arg(
        long,
        requires_all = ["dry_run", "outdated", "requested_ref"],
        conflicts_with_all = ["check", "emit_release_set"]
    )]
    pub package_only: bool,
    /// Confirm dangerous deploy modes like --head, --ref, or --force
    #[arg(long)]
    pub confirm_dangerous: bool,
    /// Check component status without building or deploying
    #[arg(long)]
    pub check: bool,
    /// Verify receipts for exactly the components deployed by this invocation
    #[arg(long, conflicts_with_all = ["check", "dry_run"])]
    pub verify: bool,
    /// Deploy even with uncommitted changes
    #[arg(long)]
    pub force: bool,
    /// Keep build dependencies (skip post-deploy cleanup)
    #[arg(long)]
    pub keep_deps: bool,
    /// Select a published release version, or assert the version in explicit local-source modes
    #[arg(long, value_parser = parse_version_arg)]
    pub version: Option<String>,
    /// Skip auto-pulling latest changes before deploy
    #[arg(long)]
    pub no_pull: bool,
    /// Deploy a local build even when its source checkout is behind its upstream
    #[arg(long)]
    pub allow_stale_source: bool,
    /// Deploy a local build even when its semantic version is older than the remote
    #[arg(long)]
    pub allow_downgrade: bool,
    /// Deploy from current branch HEAD instead of the latest tag
    #[arg(long)]
    pub head: bool,
    /// Validate this versioned release-set manifest before any deploy action
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["head", "tagged", "requested_ref", "outdated", "behind_upstream"]
    )]
    pub release_set: Option<String>,
    /// Write the planned selection as a release-set manifest pinning each
    /// release asset (requires --outdated --dry-run)
    #[arg(
        long,
        value_name = "PATH",
        requires_all = ["outdated", "dry_run"],
        conflicts_with_all = ["release_set", "head", "tagged", "requested_ref", "check"]
    )]
    pub emit_release_set: Option<String>,
    /// Deploy an exact Git ref resolved from the declared component repository
    ///
    /// `--version` is deliberately NOT in the conflict set (#10648). The two
    /// answer different questions: `--ref` selects immutable *source*, and
    /// `--version` asserts the *content* of what that source builds. Recovering
    /// a bad deploy needs both -- "deploy exactly this commit, and refuse before
    /// touching the remote unless the package it produces embeds exactly this
    /// version" -- and forcing a choice meant picking between source identity
    /// and artifact identity, or writing a release-set manifest for a
    /// one-component repair.
    ///
    /// They only looked mutually exclusive because `--version` doubles as a tag
    /// selector. It cannot do that here: `resolve_deploy_tags` is already gated
    /// on `!config.has_requested_refs()`, so with a ref requested the version
    /// reaches `PreparedDeployArtifact::validate` as a pure assertion and never
    /// selects anything.
    #[arg(
        long = "ref",
        value_name = "GIT_REF_OR_SHA",
        conflicts_with_all = ["head", "tagged", "behind_upstream", "check"]
    )]
    pub requested_ref: Option<String>,
    /// Force local tag-based build/deploy, ignoring reusable release assets
    #[arg(long)]
    pub tagged: bool,
    /// Select which deliverable a dual-deliverable component deploys
    ///
    /// A component can build a server-installed artifact *and* declare a
    /// deployment provider for a provider-owned runtime. The provider is not
    /// the exclusive owner: without this flag the route is inferred from
    /// project target configuration (`components[].deployment_provider_input`),
    /// so an optional provider never makes the server deliverable undeployable.
    /// Pass this when you want to say which target you mean (#12853).
    #[arg(long, value_enum, value_name = "TARGET")]
    pub target: Option<DeployTargetArg>,
    // Populated only by a validated release-set manifest.
    #[arg(skip)]
    exact_refs: BTreeMap<String, String>,
    #[arg(skip)]
    resolved_refs: BTreeMap<String, String>,
    #[arg(skip)]
    preflighted_source_paths: BTreeMap<String, String>,
    #[arg(skip)]
    preflighted_component_identities: BTreeMap<String, String>,
    #[arg(skip)]
    pinned_release_assets: BTreeMap<String, deploy::PinnedReleaseAsset>,
}

#[derive(Serialize)]
pub struct DeployOutput {
    pub command: String,
    pub variant: &'static str,
    pub project_id: String,
    pub all: bool,
    pub outdated: bool,
    pub behind_upstream: bool,
    pub dry_run: bool,
    pub check: bool,
    pub force: bool,
    pub results: Vec<ComponentDeployResult>,
    pub summary: DeploySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_set_identity: Option<String>,
    /// The release-set manifest written by `--emit-release-set`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_set: Option<homeboy_core::release_set::NormalizedReleaseSet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy_run_id: Option<String>,
    #[serde(
        rename = "_homeboy_actionable",
        skip_serializing_if = "Option::is_none"
    )]
    pub actionable: Option<CommandActionableMetadata>,
}

pub fn run(args: DeployArgs) -> CmdResult<impl Serialize> {
    #[derive(Serialize)]
    #[serde(untagged)]
    enum Output {
        Deploy(Box<DeployOutput>),
        Recovery(Box<homeboy_extension_contract::api::v1::ExtensionApiDeploymentProviderReconcileResponse>),
        Report(Box<report::DeployReportOutput>),
    }
    match args.command {
        Some(DeployCommand::RecoverEffects(args)) => recover_effects::run(args)
            .map(|(output, code)| (Output::Recovery(Box::new(output)), code)),
        Some(DeployCommand::Report(args)) => {
            report::run(args).map(|(output, code)| (Output::Report(Box::new(output)), code))
        }
        None => run_deploy(args).map(|(output, code)| (Output::Deploy(Box::new(output)), code)),
    }
}

fn run_deploy(mut args: DeployArgs) -> CmdResult<DeployOutput> {
    if args.release_set.is_some() && args.check {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "check",
            "--check cannot be combined with --release-set; use --dry-run to inspect every exact source ref without creating a worktree or installing dependencies",
            None,
            None,
        ));
    }
    let release_set = args
        .release_set
        .as_deref()
        .map(load_release_set)
        .transpose()?;
    validate_dangerous_mode_confirmation(&args)?;
    if let Some(release_set) = release_set.as_ref() {
        let (project_id, _) = resolve_single_deploy_target(&args)?;
        args.target_id = Some(project_id.clone());
        // A declared-empty set pins nothing: a clean no-op that never loads
        // the project or touches a remote.
        if release_set.components.is_empty() {
            return Ok((empty_release_set_output(&args, project_id, release_set), 0));
        }
        apply_release_set(release_set, &project_id, &mut args)?;
    }

    // Single-project deploy: resolve project and component IDs
    let (project_id, component_ids) = resolve_single_deploy_target(&args)?;
    args.target_id = Some(project_id.clone());
    args.component_ids = component_ids;

    // Parse JSON input if provided
    if let Some(ref spec) = args.json {
        args.component_ids = deploy::parse_bulk_component_ids(spec)?;
    }

    let config = build_config(&args, false);
    // Keep the deploy and optional receipt verification on the same SSH master.
    let _ssh_mux = homeboy_core::server::ssh_mux::scope();

    let mut result = deploy::run(&project_id, &config).map_err(|e| {
        if e.message.contains("No components configured for project")
            || e.message.contains("No deployable components found")
        {
            e.with_hint(format!(
                "Run 'homeboy project components add {} <component-id>' to add components",
                project_id
            ))
            .with_hint(
                "Run 'homeboy project status --full' to see project context and available components",
            )
        } else {
            e
        }
    })?;

    if args.verify {
        deploy::verify_deployed(&project_id, &mut result)?;
    }
    let emitted_release_set = args
        .emit_release_set
        .as_deref()
        .map(|path| emit_release_set(path, &project_id, &config, &result))
        .transpose()?;
    let exit_code = result.exit_code();

    Ok((
        DeployOutput {
            command: "deploy.run".to_string(),
            variant: "single",
            project_id: project_id.clone(),
            all: args.all,
            outdated: args.outdated,
            behind_upstream: args.behind_upstream,
            dry_run: args.dry_run,
            check: args.check,
            force: args.force,
            results: result.results,
            summary: result.summary,
            release_set_identity: release_set
                .map(|value| value.identity.clone())
                .or_else(|| emitted_release_set.as_ref().map(|set| set.identity.clone())),
            release_set: emitted_release_set,
            deploy_run_id: result.deploy_run_id,
            actionable: Some(deploy_actionable(&project_id)),
        },
        exit_code,
    ))
}

fn empty_release_set_output(
    args: &DeployArgs,
    project_id: String,
    release_set: &homeboy_core::release_set::NormalizedReleaseSet,
) -> DeployOutput {
    DeployOutput {
        command: "deploy.run".to_string(),
        variant: "single",
        actionable: Some(deploy_actionable(&project_id)),
        project_id,
        all: args.all,
        outdated: args.outdated,
        behind_upstream: args.behind_upstream,
        dry_run: args.dry_run,
        check: args.check,
        force: args.force,
        results: Vec::new(),
        summary: DeploySummary::default(),
        release_set_identity: Some(release_set.identity.clone()),
        release_set: None,
        deploy_run_id: None,
    }
}

/// Pin the dry-run plan as a release-set manifest and write it to `path`.
fn emit_release_set(
    path: &str,
    project_id: &str,
    config: &DeployConfig,
    plan: &deploy::DeployOrchestrationResult,
) -> homeboy::core::Result<homeboy_core::release_set::NormalizedReleaseSet> {
    let manifest = deploy::plan_release_set(project_id, config, plan)?;
    let json = serde_json::to_string_pretty(&manifest).map_err(|error| {
        homeboy::core::Error::internal_io(format!("Failed to encode release set: {error}"), None)
    })?;
    std::fs::write(path, json + "\n").map_err(|error| {
        homeboy::core::Error::internal_io(
            format!("Cannot write release-set manifest '{path}': {error}"),
            Some(path.to_string()),
        )
    })?;
    manifest.normalize().map_err(|error| {
        homeboy::core::Error::validation_invalid_argument("emit_release_set", error, None, None)
    })
}

// === Argument resolution helpers ===

fn validate_dangerous_mode_confirmation(args: &DeployArgs) -> homeboy::core::Result<()> {
    if args.confirm_dangerous
        || args.dry_run
        || args.check
        || (!args.head && args.requested_ref.is_none() && args.release_set.is_none() && !args.force)
    {
        return Ok(());
    }

    let dangerous_flags = [
        (args.head, "--head"),
        (args.requested_ref.is_some(), "--ref"),
        (args.release_set.is_some(), "--release-set"),
        (args.force, "--force"),
    ]
    .into_iter()
    .filter_map(|(enabled, flag)| enabled.then_some(flag))
    .collect::<Vec<_>>()
    .join(" and ");

    Err(homeboy::core::Error::validation_invalid_argument(
        "confirm_dangerous",
        format!(
            "Real deploys with {dangerous_flags} require explicit --confirm-dangerous. Use --dry-run to preview or re-run with --confirm-dangerous to deploy."
        ),
        None,
        None,
    ))
}

fn load_release_set(
    path: &str,
) -> homeboy::core::Result<homeboy_core::release_set::NormalizedReleaseSet> {
    let input = std::fs::read_to_string(path).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "release_set",
            format!("Cannot read release-set manifest '{path}': {error}"),
            None,
            None,
        )
    })?;
    homeboy_core::release_set::ReleaseSetManifest::parse_json(&input).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument("release_set", error, None, None)
    })
}

/// Prove every declared component resolves to its caller-supplied exact ref
/// before handing control to deploy orchestration. This is intentionally before
/// lifecycle creation, builds, transfers, or remote actions.
fn apply_release_set(
    release_set: &homeboy_core::release_set::NormalizedReleaseSet,
    project_id: &str,
    args: &mut DeployArgs,
) -> homeboy::core::Result<()> {
    let project = homeboy::core::project::load(project_id)?;
    let mut active = Vec::new();
    for entry in &release_set.components {
        match homeboy::core::project::resolve_project_component(&project, &entry.id) {
            Ok(component) => active.push((entry, component)),
            Err(_) if !entry.required => continue,
            Err(error) => {
                return Err(homeboy::core::Error::validation_invalid_argument(
                    "release_set",
                    format!(
                        "Required component '{}' is unavailable in project '{}': {}",
                        entry.id, project_id, error.message
                    ),
                    None,
                    None,
                ));
            }
        }
    }
    if active.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release_set",
            "Release set has no available components to deploy",
            None,
            None,
        ));
    }
    if args.requested_ref.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "ref",
            "--ref cannot be combined with --release-set; the manifest owns each component ref",
            None,
            None,
        ));
    }
    // Release-asset pins deploy published bytes; deploy verifies them before
    // any remote write. Only source refs need a clean checkout here.
    let (pinned, active): (Vec<_>, Vec<_>) = active.into_iter().partition(|(entry, _)| {
        deploy::PinnedReleaseAsset::from_release_set_entry(entry).is_some()
    });
    args.pinned_release_assets = pinned
        .iter()
        .filter_map(|(entry, _)| {
            deploy::PinnedReleaseAsset::from_release_set_entry(entry)
                .map(|pin| (entry.id.clone(), pin))
        })
        .collect();
    let mut refs = Vec::with_capacity(active.len());
    for (entry, component) in &active {
        let root = homeboy::core::git::get_git_root(&component.local_path).map_err(|_| {
            homeboy::core::Error::validation_invalid_argument(
                "release_set",
                format!("Component '{}' source is not a Git checkout", entry.id),
                None,
                None,
            )
        })?;
        let status = homeboy::core::git::run_git(
            std::path::Path::new(&root),
            &["status", "--porcelain"],
            "validate release-set source cleanliness",
        )?;
        if !status.trim().is_empty() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "release_set",
                format!("Component '{}' source checkout is dirty", entry.id),
                None,
                None,
            ));
        }
        refs.push((component, entry.requested_ref.as_str()));
    }
    let resolved_refs = homeboy_deploy::preflight_exact_refs(&refs)?;
    args.component = Some(
        pinned
            .iter()
            .chain(&active)
            .map(|(entry, _)| entry.id.clone())
            .collect(),
    );
    args.component_ids.clear();
    args.exact_refs = active
        .iter()
        .map(|(entry, _)| (entry.id.clone(), entry.requested_ref.clone()))
        .collect();
    args.resolved_refs = resolved_refs;
    args.preflighted_source_paths = active
        .iter()
        .map(|(entry, component)| (entry.id.clone(), component.local_path.clone()))
        .collect();
    args.preflighted_component_identities = active
        .iter()
        .map(|(entry, component)| {
            component
                .canonical_attachment_identity()
                .map(|identity| (entry.id.clone(), identity))
                .map_err(|error| {
                    homeboy::core::Error::internal_io(
                        format!(
                            "Failed to encode release-set component '{}': {error}",
                            entry.id
                        ),
                        None,
                    )
                })
        })
        .collect::<homeboy::core::Result<_>>()?;
    Ok(())
}

fn resolve_single_deploy_target(args: &DeployArgs) -> homeboy::core::Result<(String, Vec<String>)> {
    match (&args.project, &args.component, &args.target_id) {
        (Some(proj), Some(comps), _) => Ok((proj.clone(), comps.clone())),

        (Some(proj), None, target) => {
            let mut comps = Vec::new();
            if let Some(first) = target {
                comps.push(first.clone());
            }
            comps.extend(args.component_ids.clone());

            let has_selector_flag = args.all
                || args.outdated
                || args.behind_upstream
                || args.check
                || args.json.is_some()
                || args.release_set.is_some();
            if comps.is_empty() && !has_selector_flag {
                return Err(homeboy::core::Error::validation_invalid_argument(
                    "input",
                    "Provide component IDs with --project, or add --all/--outdated/--check",
                    None,
                    Some(DEPLOY_RECIPES.iter().map(|r| (*r).to_string()).collect()),
                ));
            }

            Ok((proj.clone(), comps))
        }

        (None, Some(comps), target) => {
            let projects = homeboy::core::project::list_ids().unwrap_or_default();

            if let Some(first) = target {
                if projects.contains(first) {
                    return Ok((first.clone(), comps.clone()));
                }
            }

            match infer_project_for_components(comps) {
                Some(proj) => Ok((proj, comps.clone())),
                None => Err(homeboy::core::Error::validation_invalid_argument(
                    "project_id",
                    "Could not infer project. Use --project flag or provide project as first argument.",
                    None,
                    None,
                )),
            }
        }

        (None, None, Some(target)) => resolve_project_components(target, &args.component_ids),
        (None, None, None) => Err(homeboy::core::Error::validation_invalid_argument(
            "input",
            "Provide component ID, project ID with --all, or use flags",
            None,
            Some(DEPLOY_RECIPES.iter().map(|r| (*r).to_string()).collect()),
        )),
    }
}

/// Accept a tag-style `v1.2.3` for `--version`. Everything downstream compares
/// it exactly against bare versions read from artifacts and targets.
fn parse_version_arg(value: &str) -> Result<String, std::convert::Infallible> {
    Ok(value
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
        .unwrap_or(value)
        .to_string())
}

fn build_config(args: &DeployArgs, skip_build: bool) -> DeployConfig {
    DeployConfig {
        component_ids: args.component_ids.clone(),
        all: args.all,
        outdated: args.outdated,
        behind_upstream: args.behind_upstream,
        dry_run: args.dry_run,
        package_only: args.package_only,
        check: args.check,
        force: args.force,
        skip_build,
        keep_deps: args.keep_deps,
        skip_deps_hydration: crate::commands::skip_deps_hydration(),
        expected_version: args.version.clone(),
        no_pull: args.no_pull,
        allow_stale_source: args.allow_stale_source,
        allow_downgrade: args.allow_downgrade,
        head: args.head,
        requested_ref: args.requested_ref.clone(),
        requested_refs: args.exact_refs.clone(),
        resolved_refs: args.resolved_refs.clone(),
        preflighted_source_paths: args.preflighted_source_paths.clone(),
        preflighted_component_identities: args.preflighted_component_identities.clone(),
        pinned_release_assets: args.pinned_release_assets.clone(),
        tagged: args.tagged,
        prepared_artifact: None,
        prepared_projection: None,
        resume_run_id: None,
        max_concurrency: 1,
        target: args.target.map(DeployTarget::from),
    }
}

fn deploy_actionable(project_id: &str) -> CommandActionableMetadata {
    CommandActionableMetadata::default().with_next_action(
        CommandNextAction::new(
            "check deployment",
            format!("homeboy deploy {project_id} --check"),
        )
        .with_kind(CommandNextActionKind::Show),
    )
}

#[cfg(test)]
#[path = "../../../../tests/commands/deploy_test.rs"]
mod deploy_test;
