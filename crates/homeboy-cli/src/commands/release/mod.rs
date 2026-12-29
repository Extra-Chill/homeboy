use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{fs, path::Path};

use homeboy::core::component;
use homeboy::core::plan::PlanStepStatus;
use homeboy::core::quality::{build_quality_steps, QualityPlanOptions};
use homeboy::core::scope::{self, Scope};
use homeboy_deploy::{self as deploy, ReleaseStateStatus};
use homeboy_release::release::{
    self, ArtifactSourceAuthorityManifest, BatchReleaseResult, ReleaseCommandInput,
    ReleaseCommandResult, ReleaseExecutionPlan, ReleasePackageResult, ReleasePhase,
    ReleasePipelineOptions, ReleasePreflightPlacement, ReleasePreflightPlacementPolicy,
    ReleasePreflightSourceIdentity, ReleaseReadinessEnvelope, ReleaseReadinessGateResult,
    ReleaseReadinessLocalOnly, ReleaseReadinessProvenance,
};

use super::utils::args::DryRunArgs;
use super::utils::response::{CommandActionableMetadata, CommandNextAction, CommandNextActionKind};
use super::CmdResult;

mod candidate;
pub mod changelog;
pub mod changes;
pub mod contains;
pub mod version;

#[cfg(test)]
mod cli_tests;

#[derive(Args)]
pub struct ReleaseArgs {
    #[command(subcommand)]
    command: Option<ReleaseSubcommand>,

    #[command(flatten)]
    execute: ReleaseExecuteArgs,
}

impl ReleaseArgs {
    /// Split `release changelog --format markdown` (rendered as raw markdown)
    /// from every other release invocation (JSON envelope).
    pub(crate) fn into_markdown_changelog(self) -> Result<changelog::ChangelogArgs, Self> {
        match self.command {
            Some(ReleaseSubcommand::Changelog(args))
                if self.execute.components.is_empty() && changelog::is_show_markdown(&args) =>
            {
                Ok(args)
            }
            command => Err(Self {
                command,
                execute: self.execute,
            }),
        }
    }
}

#[derive(Subcommand)]
enum ReleaseSubcommand {
    /// Publish immutable prerelease assets for one exact commit without advancing latest
    Candidate(candidate::CandidateArgs),
    /// Show changes since the last version tag
    Changes(changes::ChangesArgs),
    /// Show generated changelog content
    Changelog(changelog::ChangelogArgs),
    /// Version inspection helpers
    Version(ReleaseVersionArgs),
    /// Write a source-authority manifest for assembled release artifacts
    ArtifactSourceAuthority(ArtifactSourceAuthorityArgs),
    /// Report which release first contained a commit, and whether the installed build has it
    Contains(contains::ContainsArgs),
    /// Report how far the installed build is behind the newest release
    Gap(contains::GapArgs),
    /// Resolve the newest stable release coordinate from a remote tag namespace
    Resolve(ResolveArgs),
    /// Inspect retained portable release-readiness evidence
    Readiness(ReleaseReadinessArgs),
}

impl ReleaseSubcommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Candidate(_) => "candidate",
            Self::Changes(_) => "changes",
            Self::Changelog(_) => "changelog",
            Self::Version(_) => "version",
            Self::ArtifactSourceAuthority(_) => "artifact-source-authority",
            Self::Contains(_) => "contains",
            Self::Gap(_) => "gap",
            Self::Resolve(_) => "resolve",
            Self::Readiness(_) => "readiness",
        }
    }
}

#[derive(Args)]
#[command(
    after_help = "Examples:\n  homeboy release readiness list data-machine-code\n  homeboy release readiness show operation://release-readiness-123"
)]
struct ReleaseReadinessArgs {
    #[command(subcommand)]
    command: ReleaseReadinessCommand,
}

#[derive(Subcommand)]
enum ReleaseReadinessCommand {
    /// Show one retained readiness operation by operation:// reference or ID
    Show {
        /// Readiness operation:// reference or operation ID
        reference: String,
    },
    /// List retained readiness operations for a component
    List {
        /// Component whose retained readiness operations to list
        component_id: String,
    },
}

#[derive(Args)]
struct ArtifactSourceAuthorityArgs {
    /// Component prepared for finalization
    component_id: String,
    /// Directory containing the assembled publication files
    #[arg(long, value_name = "DIR")]
    dir: String,
    /// Prepared release tag
    #[arg(long)]
    tag: String,
    /// Prepared release version
    #[arg(long)]
    version: String,
    /// Exact commit the prepared tag resolves to
    #[arg(long)]
    commit: String,
    /// Exact persisted GitHub Release body to bind as a non-publication control artifact
    #[arg(long, value_name = "PATH")]
    release_notes: Option<String>,
}

#[derive(Args)]
struct ReleaseVersionArgs {
    #[command(subcommand)]
    command: version::VersionCommand,
}

#[derive(Args)]
#[command(
    after_help = "Example: homeboy release resolve https://github.com/example/monorepo.git --prefix figma-transformer"
)]
struct ResolveArgs {
    /// Remote Git repository URL or path
    repository: String,
    /// Namespaced tag prefix (for example, figma-transformer matches figma-transformer-v1.2.3)
    #[arg(long)]
    prefix: String,
}

#[derive(Args)]
pub struct ReleaseExecuteArgs {
    /// Component ID(s) to release
    pub components: Vec<String>,

    /// Release all components in a project that need a release
    #[arg(long, short = 'p')]
    pub project: Option<String>,

    /// Only release components with unreleased code commits (use with --project)
    #[arg(long)]
    pub outdated: bool,

    /// Override local_path for version file lookup (single component only)
    #[arg(long)]
    pub path: Option<String>,

    /// Run portable lint and test release gates through the existing Lab review
    /// commands before controller-owned release mutation.
    #[arg(long, value_name = "RUNNER_ID", conflicts_with = "preflight_placement")]
    preflight_runner: Option<String>,

    /// Placement policy for portable release preflight gates.
    #[arg(long, value_enum, default_value_t = ReleasePreflightPlacementArg::Local)]
    preflight_placement: ReleasePreflightPlacementArg,

    #[command(flatten)]
    dry_run_args: DryRunArgs,

    /// Emit the complete release command-result envelope on stdout.
    ///
    /// The default is a bounded operator summary; `--output <path>` always
    /// writes the complete structured result.
    #[arg(long, global = true)]
    pub full: bool,

    /// Confirm risky release execution modes.
    #[arg(long)]
    apply: bool,

    /// Deploy to all projects using this component after release
    #[arg(long)]
    deploy: bool,

    /// Recover from an interrupted release (tag + push current version)
    #[arg(long)]
    recover: bool,

    /// With --recover, inspect these finalized versions against their release
    /// tags and, with --apply, remove proven post-release entries. Repeat or
    /// comma-separate versions to repair multiple sections.
    #[arg(long, requires = "recover", value_delimiter = ',', num_args = 1.., value_name = "VERSION")]
    repair_changelog_history: Vec<String>,

    /// Provider workspace owner reference to reconcile during --recover.
    #[arg(long, value_name = "OWNER_RUN_REF")]
    owner_run_ref: Option<String>,

    /// With --recover: move a stale tag to HEAD, or recreate an unpublished
    /// divergent tagged release on the current branch. Divergent recovery also
    /// requires --bump <version> to name the tag Homeboy may replace.
    #[arg(long)]
    retag: bool,

    /// Finish a release at its tagged commit or verified release PR merge commit.
    /// Skips version bumps and changelog edits. Tags HEAD if it is the verified
    /// merge or squash commit of an untagged release PR, then runs packaging,
    /// publishing, cleanup, and post-release hooks.
    #[arg(long)]
    head: bool,

    /// Update the default branch once for every listed component of one
    /// repository: create one release commit that carries every component's
    /// version bump and tag, then push it with the tags in one atomic push.
    /// Stops there; finish each pushed release at its tag with --head. Accepts
    /// component directories as well as IDs, and moves the checkout to the
    /// remote tip of the default branch.
    #[arg(long, conflicts_with_all = ["path", "recover", "retag", "head", "protected_branch", "from_artifacts", "package_only", "deploy", "cascade", "owner_run_ref", "preflight_runner"])]
    single_push: bool,

    /// Prepare a release pull request instead of directly updating the default branch.
    /// After the PR merges, check out its merge or squash commit and run --head --apply.
    #[arg(long)]
    protected_branch: bool,

    /// Release exactly the checked-out commit, even when the default branch has
    /// moved past it. The tag points at that commit plus the version commit, and
    /// the default branch receives both through a merge. Newer commits are left
    /// for the next release.
    #[arg(long, conflicts_with_all = ["project", "recover", "retag", "head", "single_push", "protected_branch", "package_only", "cascade"])]
    exact: bool,

    /// With --exact, create the version commit and tag locally, without publishing.
    #[arg(long, requires = "exact", conflicts_with_all = ["push_prepared", "deploy"])]
    prepare_only: bool,

    /// With --exact, push the prepared HEAD and its tag after verifying its sole parent.
    #[arg(long, value_name = "SOURCE_SHA", requires = "exact", conflicts_with_all = ["dry_run", "bump", "deploy", "preflight_runner", "repair_changelog_history"])]
    push_prepared: Option<String>,

    /// Use existing release artifacts from this directory instead of running release.package.
    /// Requires --head.
    #[arg(long, value_name = "DIR")]
    from_artifacts: Option<String>,

    /// Regenerate only the release package for an existing tag at HEAD.
    /// Combine with --head --tag <tag> --apply to write a durable artifact
    /// inventory for later --head --from-artifacts finalization.
    #[arg(long)]
    package_only: bool,

    /// Existing release tag to package with --package-only.
    #[arg(long, value_name = "TAG")]
    tag: Option<String>,

    /// Skip pre-release quality checks.
    ///
    /// Bare `--skip-checks` skips ALL quality gates (lint, test).
    /// `--skip-checks=lint` (or `test`, comma- or space-separated)
    /// skips only the named checks while leaving working_tree, remote_sync,
    /// and the remaining quality checks active.
    #[arg(long, num_args = 0.., value_name = "CHECK", value_delimiter = ',')]
    skip_checks: Option<Vec<String>>,

    /// Bypass the package/build-structure validation while still running the build.
    ///
    /// `--skip-checks` only covers lint/test; it does NOT cover the
    /// build-structure validation that the packaging extension runs inside the
    /// `preflight.package`/`package` steps. Use this flag when an operator knows
    /// a build-structure assertion is a false positive and wants to ship anyway.
    /// A build that fails to produce an artifact still blocks the release —
    /// only structure assertions are bypassed (issue #5425).
    #[arg(long)]
    skip_build_validation: bool,

    /// Force a specific version bump: major, minor, patch, or an explicit version (e.g. 2.0.0).
    /// Overrides auto-detection from commit history.
    #[arg(long)]
    bump: Option<String>,

    /// Allow an explicit bump lower than Homeboy's commit-derived recommendation.
    #[arg(long)]
    force_lower_bump: bool,

    /// Skip registry/package publishing only (version bump + tag + push).
    /// This does NOT skip GitHub Release creation — a GitHub Release is still
    /// created unless you ALSO pass --no-github-release. Use when CI handles
    /// registry/package publishing after the tag is pushed.
    #[arg(long)]
    skip_publish: bool,

    /// Skip the GitHub Release creation step (the reviewer-facing release page
    /// with notes + assets on github.com). The tag is still created and pushed.
    ///
    /// SHARP / MANUAL OVERRIDE. On a manual/local release of a GitHub component,
    /// suppressing the reviewer-facing GitHub Release is almost never what you
    /// want — humans expect the release page to exist. This flag is therefore
    /// gated: pass --i-know-ci-creates-the-github-release to confirm you really
    /// intend a tag-only release because CI (or another pipeline) owns GitHub
    /// Release creation. Without that confirmation the release is refused.
    #[arg(long)]
    no_github_release: bool,

    /// Confirm that --no-github-release is intentional on a manual/local release
    /// because CI (or another pipeline) creates the GitHub Release. Required
    /// whenever --no-github-release is used on a component that would otherwise
    /// get a reviewer-facing GitHub Release.
    #[arg(long)]
    i_know_ci_creates_the_github_release: bool,

    /// Confirm an intentional manual tag-only release. Use only when no CI-owned
    /// GitHub Release automation should create the reviewer-facing release page.
    #[arg(long)]
    i_know_this_is_a_manual_tag_only_release: bool,

    /// Git identity for release commits and tags.
    /// Use "bot" for the default CI bot identity, or "Name <email>" for custom.
    /// When set, configures git user.name and user.email before committing.
    #[arg(long)]
    git_identity: Option<String>,

    /// After releasing the component, release every dependent that declares a
    /// dependency on it: update the dependent's declared dependency pin and
    /// release it with an automatic patch bump, transitively. Single-component
    /// releases only.
    #[arg(long, conflicts_with_all = ["project", "recover", "head", "protected_branch", "package_only", "deploy", "from_artifacts", "owner_run_ref", "preflight_runner"])]
    cascade: bool,

    /// Verify this reviewed --cascade --dry-run plan ID before changing any repository.
    #[arg(long, requires_all = ["cascade", "apply"], conflicts_with = "dry_run")]
    cascade_plan: Option<String>,
}

impl ReleaseArgs {
    pub(crate) fn requests_full_output(&self) -> bool {
        self.execute.full
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum ReleasePreflightPlacementArg {
    #[default]
    Local,
    Lab,
}

#[derive(Serialize)]
#[serde(tag = "command", rename = "release")]
pub struct ReleaseOutput {
    pub variant: &'static str,
    pub result: ReleaseCommandResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<release::ReleaseWorkspaceOutput>,
    #[serde(
        rename = "_homeboy_actionable",
        skip_serializing_if = "Option::is_none"
    )]
    pub actionable: Option<CommandActionableMetadata>,
}

#[derive(Serialize)]
#[serde(tag = "command", rename = "release.batch")]
pub struct BatchReleaseOutput {
    pub variant: &'static str,
    pub result: BatchReleaseResult,
}

#[derive(Serialize)]
#[serde(tag = "command", rename = "release.package")]
pub struct ReleasePackageOutput {
    pub variant: &'static str,
    pub result: ReleasePackageResult,
}

#[derive(Serialize)]
#[serde(tag = "command", rename = "release.artifact-source-authority")]
pub struct ArtifactSourceAuthorityOutput {
    pub variant: &'static str,
    pub manifest: ArtifactSourceAuthorityManifest,
}

#[derive(Serialize)]
pub struct ReleaseReadinessShowOutput {
    pub variant: &'static str,
    pub record: release::operation_record::OperationRecord,
}

#[derive(Serialize)]
pub struct ReleaseReadinessListOutput {
    pub variant: &'static str,
    pub records: Vec<release::operation_record::OperationRecord>,
}

#[derive(Serialize)]
pub struct ResolveOutput {
    pub command: &'static str,
    pub variant: &'static str,
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub no_match: Option<serde_json::Value>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum ReleaseCommandOutput {
    Candidate(candidate::CandidatePublication),
    Single(Box<ReleaseOutput>),
    Cascade {
        command: &'static str,
        #[serde(flatten)]
        output: CascadeOutput,
    },
    Batch(BatchReleaseOutput),
    Package(Box<ReleasePackageOutput>),
    ArtifactSourceAuthority(ArtifactSourceAuthorityOutput),
    Changes(changes::ChangesCommandOutput),
    Changelog(changelog::ChangelogOutput),
    Version(version::VersionOutput),
    Contains(Box<release::ReleaseContainsReport>),
    Gap(Box<release::ReleaseGapReport>),
    Resolve(ResolveOutput),
    ReadinessShow(ReleaseReadinessShowOutput),
    ReadinessList(ReleaseReadinessListOutput),
}

#[derive(Serialize)]
#[serde(tag = "variant", rename_all = "kebab-case")]
pub enum CascadeOutput {
    #[serde(rename = "cascade-preview")]
    Preview { cascade_plan: release::CascadePlan },
    #[serde(rename = "cascade-applied")]
    Applied { cascade: release::CascadeResult },
}

fn map_nested<T>(
    result: CmdResult<T>,
    wrap: impl FnOnce(T) -> ReleaseCommandOutput,
) -> CmdResult<ReleaseCommandOutput> {
    result.map(|(output, code)| (wrap(output), code))
}

fn artifact_source_authority_release_notes(
    args: &ArtifactSourceAuthorityArgs,
) -> Option<std::path::PathBuf> {
    let current_dir = std::env::current_dir().ok();
    let component_path = component::load(&args.component_id)
        .ok()
        .map(|component| std::path::PathBuf::from(component.local_path));
    select_artifact_source_authority_release_notes(
        args.release_notes.as_deref(),
        current_dir.as_deref(),
        component_path.as_deref(),
        &args.tag,
    )
}

fn select_artifact_source_authority_release_notes(
    explicit: Option<&str>,
    current_dir: Option<&std::path::Path>,
    component_path: Option<&std::path::Path>,
    tag: &str,
) -> Option<std::path::PathBuf> {
    if let Some(path) = explicit {
        return Some(std::path::PathBuf::from(path));
    }
    [current_dir, component_path]
        .into_iter()
        .flatten()
        .find_map(|path| {
            let path = path.join(release::release_notes_path(tag));
            path.is_file().then_some(path)
        })
}

impl ReleaseExecuteArgs {
    fn pipeline_options(&self) -> ReleasePipelineOptions {
        ReleasePipelineOptions {
            deploy: self.deploy,
            skip_publish: self.skip_publish,
            head: self.head,
            from_artifacts: self.from_artifacts.clone(),
            protected_branch: self.protected_branch,
            protected_branch_resume: false,
            exact: self.exact,
            prepare_only: self.prepare_only,
            push_prepared: self.push_prepared.clone(),
        }
    }

    fn execution_plan(&self, skip_checks: bool) -> ReleaseExecutionPlan {
        let phase = if self.recover {
            ReleasePhase::Recover
        } else if self.dry_run_args.dry_run {
            ReleasePhase::Plan
        } else if self.deploy {
            ReleasePhase::Deploy
        } else if self.skip_publish || self.prepare_only || self.push_prepared.is_some() {
            ReleasePhase::Prepare
        } else {
            ReleasePhase::Publish
        };

        let apply_risks = [
            (self.deploy, "--deploy"),
            (self.recover, "--recover"),
            (self.retag, "--retag"),
            (self.head, "--head"),
            (self.push_prepared.is_some(), "--push-prepared"),
            (self.package_only, "--package-only"),
            (skip_checks, "bare --skip-checks"),
        ]
        .into_iter()
        .filter_map(|(enabled, flag)| enabled.then_some(flag))
        .collect::<Vec<_>>();

        let requires_apply = self.repair_changelog_history.is_empty()
            && !self.apply
            && !self.dry_run_args.dry_run
            && !apply_risks.is_empty();

        ReleaseExecutionPlan::new(phase, requires_apply, apply_risks)
    }

    /// Resolve `--skip-checks` into (skip-all, granular-check-list).
    ///
    /// - Flag absent → `(false, [])`: run every quality gate.
    /// - Bare `--skip-checks` → `(true, [])`: skip all quality gates.
    /// - `--skip-checks=lint` (or `test`, repeatable/comma-separated) →
    ///   `(false, ["lint"])`: skip only the named gates.
    ///
    /// Unknown check names are rejected so a typo never silently runs the gate.
    fn resolve_skip_checks(&self) -> homeboy::core::Result<(bool, Vec<String>)> {
        const SKIPPABLE_CHECKS: [&str; 2] = ["lint", "test"];
        match &self.skip_checks {
            None => Ok((false, Vec::new())),
            Some(values) if values.is_empty() => Ok((true, Vec::new())),
            Some(values) => {
                let mut granular = Vec::new();
                for value in values {
                    let check = value.trim().to_ascii_lowercase();
                    let normalized = if check == "tests" {
                        "test"
                    } else {
                        check.as_str()
                    };
                    if !SKIPPABLE_CHECKS.contains(&normalized) {
                        return Err(homeboy::core::Error::validation_invalid_argument(
                            "skip-checks",
                            format!(
                                "Unknown check '{}' for --skip-checks. Valid checks: {}",
                                value,
                                SKIPPABLE_CHECKS.join(", ")
                            ),
                            Some(value.clone()),
                            Some(vec![
                                "Use --skip-checks (no value) to skip all quality checks"
                                    .to_string(),
                                "Use --skip-checks=lint to skip only the lint gate".to_string(),
                            ]),
                        ));
                    }
                    if !granular.iter().any(|c: &String| c == normalized) {
                        granular.push(normalized.to_string());
                    }
                }
                Ok((false, granular))
            }
        }
    }
}

fn validate_helper_position(args: &ReleaseArgs) -> homeboy::core::Result<()> {
    let Some((component, rest)) = args.execute.components.split_first() else {
        return Ok(());
    };
    let helper = rest
        .iter()
        .map(String::as_str)
        .find(|name| ReleaseSubcommand::has_subcommand(name) || *name == "help")
        // An intervening option can make clap recognize a subcommand even
        // after it has already collected positional components.
        .or_else(|| args.command.as_ref().map(ReleaseSubcommand::name));
    let Some(helper) = helper else {
        return Ok(());
    };
    let invocation = match helper {
        "version" | "changelog" => format!("{helper} show {component}"),
        "readiness" => format!("readiness list {component}"),
        "contains" => format!("contains {component} <commit>"),
        "candidate" => format!("candidate {component} --sha <SHA> --from-artifacts <DIR> --version <VERSION>"),
        "artifact-source-authority" => format!("artifact-source-authority {component} --dir <DIR> --tag <TAG> --version <VERSION> --commit <SHA>"),
        "resolve" => "resolve <repository> --prefix <tag-prefix>".to_string(),
        "help" => "--help".to_string(),
        _ => format!("{helper} {component}"),
    };
    Err(homeboy::core::Error::invalid_argument_for(
        "components",
        format!("Release helper '{helper}' must come before component IDs"),
        helper,
    )
    .with_hint(format!("Try: homeboy release {invocation}")))
}

pub fn run(args: ReleaseArgs) -> CmdResult<ReleaseCommandOutput> {
    validate_helper_position(&args)?;
    eprintln!("[release] stage: dispatching subcommand");
    match args.command {
        Some(ReleaseSubcommand::Candidate(args)) => {
            eprintln!("[release] stage: preparing candidate publication");
            return map_nested(candidate::run(args), ReleaseCommandOutput::Candidate);
        }
        Some(ReleaseSubcommand::Changes(args)) => {
            return map_nested(changes::run(args), ReleaseCommandOutput::Changes);
        }
        Some(ReleaseSubcommand::Changelog(args)) => {
            eprintln!("[release] stage: reading changelog");
            return map_nested(changelog::run(args), ReleaseCommandOutput::Changelog);
        }
        Some(ReleaseSubcommand::Version(args)) => {
            return map_nested(
                version::run_command(args.command),
                ReleaseCommandOutput::Version,
            );
        }
        Some(ReleaseSubcommand::Contains(args)) => {
            eprintln!("[release] stage: checking release containment");
            return map_nested(contains::run_contains(args), |report| {
                ReleaseCommandOutput::Contains(Box::new(report))
            });
        }
        Some(ReleaseSubcommand::Gap(args)) => {
            eprintln!("[release] stage: calculating release gap");
            return map_nested(contains::run_gap(args), |report| {
                ReleaseCommandOutput::Gap(Box::new(report))
            });
        }
        Some(ReleaseSubcommand::Resolve(args)) => {
            eprintln!("[release] stage: resolving remote release tag");
            let coordinate = homeboy_core::git::get_latest_remote_release_with_prefix(
                &args.repository,
                Some(&args.prefix),
                Duration::from_secs(30),
            )?;
            let output = match coordinate {
                Some(coordinate) => ResolveOutput {
                    command: "release.resolve",
                    variant: "resolve",
                    repository: args.repository,
                    version: Some(coordinate.version),
                    tag: Some(coordinate.tag),
                    commit: Some(coordinate.commit),
                    no_match: None,
                },
                None => ResolveOutput {
                    command: "release.resolve",
                    variant: "resolve",
                    repository: args.repository,
                    version: None,
                    tag: None,
                    commit: None,
                    no_match: Some(serde_json::Value::Null),
                },
            };
            return Ok((ReleaseCommandOutput::Resolve(output), 0));
        }
        Some(ReleaseSubcommand::ArtifactSourceAuthority(args)) => {
            eprintln!("[release] stage: writing artifact source authority");
            let release_notes = artifact_source_authority_release_notes(&args);
            let manifest = release::write_artifact_source_authority_manifest(
                Path::new(&args.dir),
                &args.component_id,
                &args.tag,
                &args.version,
                &args.commit,
                release_notes.as_deref(),
            )?;
            return Ok((
                ReleaseCommandOutput::ArtifactSourceAuthority(ArtifactSourceAuthorityOutput {
                    variant: "artifact-source-authority",
                    manifest,
                }),
                0,
            ));
        }
        Some(ReleaseSubcommand::Readiness(args)) => match args.command {
            ReleaseReadinessCommand::Show { reference } => {
                eprintln!("[release] stage: loading readiness record");
                // The readiness subcommand is its own unit of work, so it
                // resolves roots once and binds the record store to them
                // rather than letting each store call rediscover a home
                // (#7505).
                let store = release::operation_record::OperationRecordStore::in_roots(
                    &homeboy::core::paths::PathRoots::from_environment()?,
                );
                let owner_run_ref = reference.strip_prefix("operation://").unwrap_or(&reference);
                let record = store.load(owner_run_ref)?.ok_or_else(|| {
                    homeboy::core::Error::validation_invalid_argument(
                        "reference",
                        "release readiness operation does not exist",
                        Some(reference.clone()),
                        None,
                    )
                })?;
                if record.operation != "release_readiness" {
                    return Err(homeboy::core::Error::validation_invalid_argument(
                        "reference",
                        "operation reference is not a release readiness record",
                        Some(reference),
                        None,
                    ));
                }
                return Ok((
                    ReleaseCommandOutput::ReadinessShow(ReleaseReadinessShowOutput {
                        variant: "readiness-show",
                        record,
                    }),
                    0,
                ));
            }
            ReleaseReadinessCommand::List { component_id } => {
                eprintln!("[release] stage: listing readiness records");
                let store = release::operation_record::OperationRecordStore::in_roots(
                    &homeboy::core::paths::PathRoots::from_environment()?,
                );
                let records = store.for_subject("release_readiness", &component_id, false)?;
                return Ok((
                    ReleaseCommandOutput::ReadinessList(ReleaseReadinessListOutput {
                        variant: "readiness-list",
                        records,
                    }),
                    0,
                ));
            }
        },
        None => {}
    }

    eprintln!("[release] stage: executing release pipeline");
    run_execute(args.execute)
}

fn run_portable_preflight(
    args: &ReleaseExecuteArgs,
    component_id: &str,
    skip_all: bool,
    skipped: &[String],
) -> homeboy::core::Result<Option<ReleaseReadinessEnvelope>> {
    run_portable_preflight_with(
        &CliPortableStageDispatcher,
        args,
        component_id,
        skip_all,
        skipped,
    )
}

struct PortableStageRequest<'a> {
    gate: &'a str,
    component_id: &'a str,
    path: &'a str,
    source_commit: &'a str,
    requested_runner_id: Option<&'a str>,
    placement: ReleasePreflightPlacementArg,
}

#[derive(Debug, Clone)]
struct PortableStageChildResult {
    passed: bool,
    runner_id: Option<String>,
    evidence_refs: Vec<String>,
    provenance: Option<ReleaseReadinessProvenance>,
    failure: Option<String>,
}

trait PortableStageDispatcher {
    fn dispatch(
        &self,
        request: PortableStageRequest<'_>,
    ) -> homeboy::core::Result<PortableStageChildResult>;
}

struct CliPortableStageDispatcher;

impl PortableStageDispatcher for CliPortableStageDispatcher {
    fn dispatch(
        &self,
        request: PortableStageRequest<'_>,
    ) -> homeboy::core::Result<PortableStageChildResult> {
        let executable = std::env::current_exe().map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some("release preflight executable".to_string()),
            )
        })?;
        let mut command = Command::new(executable);
        // The release decision requires terminal gate evidence, not handoff.
        command.arg("--wait");
        let output_dir = tempfile::tempdir().map_err(|error| {
            homeboy::core::Error::internal_io(
                format!(
                    "create portable release {} preflight output directory: {error}",
                    request.gate
                ),
                Some(request.path.to_string()),
            )
        })?;
        let output_path = output_dir.path().join("command-result.json");
        command.args(["--output", output_path.to_string_lossy().as_ref()]);
        if let Some(runner_id) = request.requested_runner_id {
            command.args(["--runner", runner_id]);
        } else if matches!(request.placement, ReleasePreflightPlacementArg::Lab) {
            command.args(["--placement", "lab"]);
        }
        command.args([
            "review",
            request.gate,
            request.component_id,
            "--path",
            request.path,
            "--release-readiness-source",
            request.source_commit,
        ]);
        // Review dependencies may stream ordinary progress on stdout. The
        // global output file is the machine contract; retaining stdout here
        // would both corrupt that contract and buffer unbounded gate logs.
        command.stdout(Stdio::null());
        let output = command.output().map_err(|error| {
            homeboy::core::Error::internal_io(
                format!("start portable release {} preflight: {error}", request.gate),
                Some(request.path.to_string()),
            )
        })?;
        let process_passed = output.status.success();
        let mut child =
            match read_portable_review_child_envelope(&output_path, request.gate, &output.stderr) {
                Ok(envelope) => {
                    envelope.project(process_passed, request.source_commit, request.gate)?
                }
                Err(error) if !process_passed => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let reason = if stderr.trim().is_empty() {
                        format!("{} ({})", error.message, output.status)
                    } else {
                        homeboy_engine_primitives::text::truncate_tail_chars(
                            stderr.trim(),
                            4096,
                            "[child stderr truncated]\n",
                        )
                    };
                    PortableStageChildResult {
                        passed: false,
                        runner_id: None,
                        evidence_refs: Vec::new(),
                        provenance: None,
                        failure: Some(reason),
                    }
                }
                Err(error) => return Err(error),
            };
        if !child.passed && child.runner_id.is_none() {
            child.runner_id = request.requested_runner_id.map(str::to_string);
        }
        Ok(child)
    }
}

fn read_portable_review_child_envelope(
    path: &Path,
    gate: &str,
    stderr: &[u8],
) -> homeboy::core::Result<PortableReviewChildEnvelope> {
    let result = fs::read(path).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            format!("portable {gate} preflight returned no structured command-result: {error}"),
            Some(String::from_utf8_lossy(stderr).to_string()),
            None,
        )
    })?;
    serde_json::from_slice(&result).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            format!(
                "portable {gate} preflight returned invalid structured command-result JSON: {error}"
            ),
            Some(String::from_utf8_lossy(stderr).to_string()),
            None,
        )
    })
}

/// Stable subset of a child command-result envelope consumed by release.
/// Release deliberately retains only durable references and resolved placement,
/// never an opaque copy of child JSON.
#[derive(Deserialize)]
struct PortableReviewChildEnvelope {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    run: Option<PortableChildRunRef>,
    #[serde(default)]
    refs: PortableChildRefs,
    #[serde(default)]
    artifacts: Vec<PortableChildArtifactRef>,
    #[serde(default)]
    evidence: Vec<PortableChildArtifactRef>,
    #[serde(default)]
    data: serde_json::Value,
    summary: Option<String>,
    exit_code: Option<i32>,
    diagnostics: Option<PortableChildDiagnostics>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct PortableChildDiagnostics {
    message: String,
    failure_digest: Option<PortableChildFailureDigest>,
}

#[derive(Deserialize)]
struct PortableChildFailureDigest {
    summary: String,
    #[serde(default)]
    artifact_refs: Vec<PortableChildArtifactRef>,
}

#[derive(Default, Deserialize)]
struct PortableChildRefs {
    #[serde(default)]
    runs: Vec<PortableChildRunRef>,
}

#[derive(Deserialize)]
struct PortableChildRunRef {
    id: String,
}
#[derive(Deserialize)]
struct PortableChildArtifactRef {
    uri: String,
}
#[derive(Deserialize)]
struct PortableChildReadinessEvidence {
    gate: String,
    requested_source_commit: String,
    source_commit: String,
    runner_id: Option<String>,
    provenance: ReleaseReadinessProvenance,
}
impl PortableReviewChildEnvelope {
    fn project(
        self,
        process_passed: bool,
        requested_source_commit: &str,
        expected_gate: &str,
    ) -> homeboy::core::Result<PortableStageChildResult> {
        let mut evidence_refs = self
            .evidence
            .into_iter()
            .map(|reference| reference.uri)
            .collect::<Vec<_>>();
        evidence_refs.extend(self.artifacts.into_iter().map(|reference| reference.uri));
        if let Some(run) = self.run.as_ref() {
            evidence_refs.push(format!("run://{}", run.id));
        }
        evidence_refs.extend(
            self.refs
                .runs
                .into_iter()
                .map(|run| format!("run://{}", run.id)),
        );
        let digest = self
            .diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.failure_digest.as_ref());
        if let Some(digest) = digest {
            evidence_refs.extend(
                digest
                    .artifact_refs
                    .iter()
                    .map(|reference| reference.uri.clone()),
            );
        }
        evidence_refs.sort();
        evidence_refs.dedup();
        let passed = process_passed
            && self.success
            && self.exit_code.unwrap_or(0) == 0
            && self.error.is_none();
        // Decode readiness independently so an absent or malformed payload never
        // masks the diagnostics or references of a failed child.
        let readiness = self
            .data
            .get("release_readiness")
            .and_then(|value| PortableChildReadinessEvidence::deserialize(value).ok());
        let failure = if passed {
            let readiness = readiness.as_ref().ok_or_else(|| {
                homeboy::core::Error::validation_invalid_argument(
                    "release.preflight",
                    "portable child claimed success without valid typed readiness evidence",
                    None,
                    None,
                )
            })?;
            validate_portable_child_success(
                readiness,
                requested_source_commit,
                expected_gate,
                &evidence_refs,
            )?;
            None
        } else {
            Some(
                digest
                    .map(|digest| digest.summary.as_str())
                    .or(self.summary.as_deref())
                    .or(self
                        .diagnostics
                        .as_ref()
                        .map(|diagnostics| diagnostics.message.as_str()))
                    .or(self.error.as_ref().and_then(|error| {
                        error
                            .as_str()
                            .or_else(|| error.get("message").and_then(serde_json::Value::as_str))
                    }))
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "portable {expected_gate} preflight failed without reporting a cause"
                        )
                    }),
            )
        };
        Ok(PortableStageChildResult {
            passed,
            runner_id: readiness
                .as_ref()
                .and_then(|readiness| readiness.runner_id.clone()),
            evidence_refs,
            provenance: readiness.map(|readiness| readiness.provenance),
            failure,
        })
    }
}

fn validate_portable_child_success(
    child: &PortableChildReadinessEvidence,
    requested_source_commit: &str,
    expected_gate: &str,
    evidence_refs: &[String],
) -> homeboy::core::Result<()> {
    if child.gate != expected_gate {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child readiness gate does not match the requested release gate",
            Some(child.gate.clone()),
            None,
        ));
    }
    if child.source_commit != requested_source_commit {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child source commit does not match frozen release source",
            Some(child.source_commit.clone()),
            None,
        ));
    }
    if child.requested_source_commit != requested_source_commit {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child did not retain the frozen release source request",
            Some(child.requested_source_commit.clone()),
            None,
        ));
    }
    if child.runner_id.is_none() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child omitted its resolved runner ID",
            None,
            None,
        ));
    }
    if evidence_refs.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child omitted durable run, artifact, or evidence references",
            None,
            None,
        ));
    }
    if ReleaseReadinessProvenance::is_empty(&child.provenance) {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "release.preflight",
            "portable child omitted immutable dependency and extension provenance",
            None,
            None,
        ));
    }
    Ok(())
}

fn run_portable_preflight_with(
    dispatcher: &dyn PortableStageDispatcher,
    args: &ReleaseExecuteArgs,
    component_id: &str,
    skip_all: bool,
    skipped: &[String],
) -> homeboy::core::Result<Option<ReleaseReadinessEnvelope>> {
    let runner_id = args.preflight_runner.as_deref();
    if runner_id.is_none() && !matches!(args.preflight_placement, ReleasePreflightPlacementArg::Lab)
    {
        return Ok(None);
    }
    let component = component::resolve_effective(Some(component_id), args.path.as_deref(), None)?;
    let commit = homeboy::core::git::get_head_commit(&component.local_path)?;
    let mut gate_results = Vec::new();
    let mut evidence_refs = Vec::new();
    let mut resolved_runner_id = None;
    let quality_steps = build_quality_steps(
        &QualityPlanOptions::release_preflight(component_id, skip_all).with_granular_skips(skipped),
    );
    for step in quality_steps {
        let gate = step.id.strip_prefix("preflight.").ok_or_else(|| {
            homeboy::core::Error::internal_unexpected(format!(
                "release preflight quality step has invalid ID '{}'",
                step.id
            ))
        })?;
        if step.status == PlanStepStatus::Disabled {
            gate_results.push(ReleaseReadinessGateResult {
                gate: gate.to_string(),
                status: "skipped".to_string(),
                reason: step
                    .inputs
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                source_sha: Some(commit.clone()),
                runner_id: None,
                evidence_refs: Vec::new(),
                provenance: None,
                local_only: None,
            });
            continue;
        }
        let child = dispatcher.dispatch(PortableStageRequest {
            gate,
            component_id,
            path: &component.local_path,
            source_commit: &commit,
            requested_runner_id: runner_id,
            placement: args.preflight_placement,
        });
        match child {
            Ok(child) => {
                resolved_runner_id = child.runner_id.clone().or(resolved_runner_id);
                evidence_refs.extend(child.evidence_refs.iter().cloned());
                gate_results.push(ReleaseReadinessGateResult {
                    gate: gate.to_string(),
                    status: if child.passed { "passed" } else { "failed" }.to_string(),
                    reason: child.failure,
                    source_sha: Some(commit.clone()),
                    runner_id: child.runner_id,
                    evidence_refs: child.evidence_refs,
                    provenance: child.provenance,
                    local_only: None,
                });
            }
            Err(error) => {
                // Keep dispatch failures alongside other gate outcomes. The
                // retained readiness operation makes this error durable.
                gate_results.push(ReleaseReadinessGateResult {
                    gate: gate.to_string(),
                    status: "failed".to_string(),
                    reason: Some(format!("portable dispatch failed: {error}")),
                    source_sha: Some(commit.clone()),
                    runner_id: runner_id.map(str::to_string),
                    evidence_refs: Vec::new(),
                    provenance: None,
                    local_only: None,
                });
            }
        }
    }
    // Package preflight owns release-specific lockfile and local-dependency
    // guards. No portable review command exposes that contract yet, so retain
    // the explicit controller placement while other gates still offload.
    gate_results.push(ReleaseReadinessGateResult {
        gate: "package_preflight".to_string(),
        status: "local_only".to_string(),
        reason: Some("release package guards have no portable command contract".to_string()),
        source_sha: Some(commit.clone()),
        runner_id: None,
        evidence_refs: Vec::new(),
        provenance: None,
        local_only: Some(ReleaseReadinessLocalOnly {
            reason: "release package guards have no portable command contract".to_string(),
            continuation: "preflight.package".to_string(),
        }),
    });
    let placement = ReleasePreflightPlacement {
        policy: if runner_id.is_some()
            || matches!(args.preflight_placement, ReleasePreflightPlacementArg::Lab)
        {
            ReleasePreflightPlacementPolicy::Lab
        } else {
            ReleasePreflightPlacementPolicy::Local
        },
        runner_id: resolved_runner_id
            .clone()
            .or_else(|| runner_id.map(str::to_string)),
    };
    Ok(Some(ReleaseReadinessEnvelope {
        source: ReleasePreflightSourceIdentity { commit },
        placement,
        runner_id: resolved_runner_id.or_else(|| runner_id.map(str::to_string)),
        evidence_refs,
        provenance: gate_results
            .iter()
            .filter_map(|gate| gate.provenance.as_ref())
            .fold(
                ReleaseReadinessProvenance::default(),
                |mut all, provenance| {
                    all.dependencies.extend(provenance.dependencies.clone());
                    all.extensions.extend(provenance.extensions.clone());
                    all
                },
            ),
        gate_results,
    }))
}

fn run_execute(args: ReleaseExecuteArgs) -> CmdResult<ReleaseCommandOutput> {
    let (skip_checks, mut skip_checks_granular) = args.resolve_skip_checks()?;
    let execution = args.execution_plan(skip_checks);
    validate_apply_boundary(&execution)?;
    if args.retag && !args.recover {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "retag",
            "--retag is a recovery operation and requires --recover",
            None,
            None,
        ));
    }
    if args.protected_branch && args.recover {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "protected-branch",
            "--protected-branch has separate prepare and --head finalization phases; it cannot be combined with --recover",
            None,
            None,
        ));
    }
    let component_ids = resolve_component_ids(&args, &args.components)?;
    validate_positional_component_ids(&args, &component_ids)?;
    if args.exact && component_ids.len() != 1 {
        return Err(homeboy::core::Error::invalid_argument(
            "exact",
            "--exact requires a single component",
        ));
    }
    if args.cascade {
        return run_cascade(args, &component_ids, skip_checks, skip_checks_granular);
    }
    if args.package_only {
        validate_package_only_intent(&args, &component_ids)?;
    }
    if (component_ids.len() > 1 || args.single_push)
        && (args.preflight_runner.is_some()
            || matches!(args.preflight_placement, ReleasePreflightPlacementArg::Lab))
    {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "preflight-runner",
            "portable release preflight currently requires one component",
            None,
            None,
        ));
    }
    // A component whose CI owns its releases (`release.owner: ci`) is reported
    // before portable preflight dispatches any gate (#15896). The release
    // crate repeats this check, so batch and library callers defer as well.
    if component_ids.len() == 1 && !args.recover && !args.package_only && !args.single_push {
        let probe = ReleaseCommandInput {
            component_id: component_ids[0].clone(),
            path_override: args.path.clone(),
            dry_run: args.dry_run_args.dry_run,
            execution: Some(execution.clone()),
            ..Default::default()
        };
        if let Some(result) = release::ci_owned_release_result(&probe)? {
            return Ok((
                ReleaseCommandOutput::Single(Box::new(ReleaseOutput {
                    variant: "single",
                    actionable: release_actionable_metadata(&result),
                    result,
                    workspace: None,
                })),
                0,
            ));
        }
    }
    let readiness = if component_ids.len() == 1 && !args.single_push && args.push_prepared.is_none()
    {
        run_portable_preflight(&args, &component_ids[0], skip_checks, &skip_checks_granular)?
    } else {
        None
    };
    if readiness.is_some() {
        for gate in ["lint", "test"] {
            if !skip_checks_granular.iter().any(|existing| existing == gate) {
                skip_checks_granular.push(gate.to_string());
            }
        }
    }
    let bump_override = args.bump.clone();

    guard_no_github_release(&args, &component_ids)?;

    if args.package_only {
        if readiness
            .as_ref()
            .is_some_and(|value| !release::readiness_is_valid(value))
        {
            let input = ReleaseCommandInput {
                component_id: component_ids[0].clone(),
                path_override: args.path.clone(),
                readiness,
                ..Default::default()
            };
            return match release::run_command_with_workspace(input, args.owner_run_ref.as_deref()) {
                Ok(_) => Err(homeboy::core::Error::internal_unexpected(
                    "invalid readiness unexpectedly passed",
                )),
                Err(error) => Err(error),
            };
        }
        return run_package_only(args, &component_ids, readiness.as_ref());
    }

    // Single component: use the original single-release flow
    if component_ids.len() == 1 && !args.single_push {
        let component_id = &component_ids[0];
        let input = ReleaseCommandInput {
            component_id: component_id.clone(),
            path_override: args.path.clone(),
            // Changelog-history recovery is detection-only unless the operator
            // explicitly applies it. An explicit dry run remains authoritative.
            dry_run: args.dry_run_args.dry_run
                || (!args.repair_changelog_history.is_empty() && !args.apply),
            recover: args.recover,
            repair_changelog_history: args.repair_changelog_history.clone(),
            retag: args.retag,
            skip_checks,
            skip_checks_granular: skip_checks_granular.clone(),
            skip_build_validation: args.skip_build_validation,
            skip_deps_hydration: crate::commands::skip_deps_hydration(),
            bump_override: bump_override.clone(),
            force_lower_bump: args.force_lower_bump,
            pipeline: args.pipeline_options(),
            skip_github_release: args.no_github_release,
            git_identity: args.git_identity.clone(),
            execution: Some(execution.clone()),
            readiness,
        };
        let (workspace_result, exit_code) =
            release::run_command_with_workspace(input.clone(), args.owner_run_ref.as_deref())?;
        let result = workspace_result.result;

        return Ok((
            ReleaseCommandOutput::Single(Box::new(ReleaseOutput {
                variant: "single",
                actionable: release_actionable_metadata(&result),
                result,
                workspace: workspace_result.workspace,
            })),
            exit_code,
        ));
    }

    // Multiple components: batch release
    if args.path.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "path",
            "--path is not supported for batch releases (multiple components)",
            None,
            None,
        ));
    }
    if args.recover {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "recover",
            "--recover is not supported for batch releases — run recovery per-component",
            None,
            None,
        ));
    }
    if args.head {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "head",
            "--head is not supported for batch releases — finish one component release at a time",
            None,
            None,
        ));
    }
    if args.protected_branch {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "protected-branch",
            "--protected-branch is not supported for batch releases — prepare and finalize one component at a time",
            None,
            None,
        ));
    }
    if args.from_artifacts.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "from-artifacts",
            "--from-artifacts requires --head and is not supported for batch releases",
            args.from_artifacts.clone(),
            None,
        ));
    }

    let input_template = ReleaseCommandInput {
        component_id: String::new(), // overridden per component
        path_override: None,
        dry_run: args.dry_run_args.dry_run,
        recover: false,
        repair_changelog_history: Vec::new(),
        retag: false,
        skip_checks,
        skip_checks_granular,
        skip_build_validation: args.skip_build_validation,
        skip_deps_hydration: crate::commands::skip_deps_hydration(),
        bump_override,
        force_lower_bump: args.force_lower_bump,
        pipeline: ReleasePipelineOptions {
            deploy: args.deploy,
            skip_publish: args.skip_publish,
            head: false,
            from_artifacts: None,
            protected_branch: false,
            protected_branch_resume: false,
            ..Default::default()
        },
        skip_github_release: args.no_github_release,
        git_identity: args.git_identity.clone(),
        execution: Some(execution),
        readiness: None,
    };

    let batch_result = if args.single_push {
        release::run_single_push(&component_ids, &input_template)?
    } else {
        release::run_batch(&component_ids, &input_template)
    };
    // A batch that produced zero releases (all components skipped, none failed)
    // exits with the dedicated skip code so the envelope reports success:false —
    // matching single-release behavior (issue #4316). A batch with at least one
    // real release exits 0; any failure exits 1.
    let exit_code = if batch_result.summary.failed > 0 {
        1
    } else if batch_result.summary.released + batch_result.summary.pushed == 0
        && batch_result.summary.skipped > 0
    {
        release::SKIPPED_RELEASE_EXIT_CODE
    } else {
        0
    };

    Ok((
        ReleaseCommandOutput::Batch(BatchReleaseOutput {
            variant: "batch",
            result: batch_result,
        }),
        exit_code,
    ))
}

fn release_actionable_metadata(result: &ReleaseCommandResult) -> Option<CommandActionableMetadata> {
    let mut metadata = CommandActionableMetadata::default();
    if let Some(ci) = result.ci_release.as_ref() {
        metadata = metadata.with_next_action(
            CommandNextAction::new("follow the CI-owned release", &ci.next_action)
                .with_kind(CommandNextActionKind::Watch),
        );
    }
    if let Some(command) = result.continuation_command.as_ref() {
        metadata = metadata.with_next_action(
            CommandNextAction::new("finish release publication", command)
                .with_kind(CommandNextActionKind::Repair),
        );
    }
    if let Some(reference) = result.readiness.as_ref().and_then(|readiness| {
        readiness
            .evidence_refs
            .iter()
            .find_map(|reference| reference.strip_prefix("operation://"))
    }) {
        metadata = metadata.with_next_action(
            CommandNextAction::new(
                "inspect release readiness",
                format!("homeboy release readiness show {reference}"),
            )
            .with_kind(CommandNextActionKind::Show),
        );
    }
    (!metadata.is_empty()).then_some(metadata)
}

fn run_cascade(
    args: ReleaseExecuteArgs,
    component_ids: &[String],
    skip_checks: bool,
    skip_checks_granular: Vec<String>,
) -> CmdResult<ReleaseCommandOutput> {
    let [component_id] = component_ids else {
        return Err(homeboy::core::Error::invalid_argument(
            "cascade",
            "Cascade requires one root component",
        ));
    };
    if matches!(args.preflight_placement, ReleasePreflightPlacementArg::Lab) {
        return Err(homeboy::core::Error::invalid_argument(
            "cascade",
            "Lab-preflight releases require separate authorization per component",
        ));
    }
    let dry_run = args.dry_run_args.dry_run;
    if !dry_run && (!args.apply || args.cascade_plan.is_none()) {
        return Err(homeboy::core::Error::invalid_argument(
            "cascade",
            "Run --cascade --dry-run first, then pass --cascade --apply --cascade-plan <ID>",
        ));
    }
    if args.no_github_release && !args.i_know_this_is_a_manual_tag_only_release {
        return Err(homeboy::core::Error::invalid_argument("cascade", "Cascade tag-only releases require --i-know-this-is-a-manual-tag-only-release for every node"));
    }
    let input = ReleaseCommandInput {
        pipeline: args.pipeline_options(),
        component_id: component_id.clone(),
        path_override: args.path,
        dry_run,
        skip_checks,
        skip_checks_granular,
        skip_build_validation: args.skip_build_validation,
        skip_deps_hydration: crate::commands::skip_deps_hydration(),
        bump_override: args.bump,
        force_lower_bump: args.force_lower_bump,
        skip_github_release: args.no_github_release,
        git_identity: args.git_identity,
        ..Default::default()
    };
    let output = if let Some(id) = args.cascade_plan {
        CascadeOutput::Applied {
            cascade: release::apply_cascade(&input, &id)?,
        }
    } else {
        CascadeOutput::Preview {
            cascade_plan: release::plan_cascade(&input)?,
        }
    };
    Ok((
        ReleaseCommandOutput::Cascade {
            command: "release",
            output,
        },
        0,
    ))
}

fn run_package_only(
    args: ReleaseExecuteArgs,
    component_ids: &[String],
    readiness: Option<&ReleaseReadinessEnvelope>,
) -> CmdResult<ReleaseCommandOutput> {
    validate_package_only_intent(&args, component_ids)?;
    if component_ids.len() != 1 {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "components",
            "--package-only supports exactly one component",
            None,
            Some(vec![
                "Run package recovery once per component: homeboy release <component-id> --package-only --tag <tag> --apply".to_string(),
            ]),
        ));
    }
    if args.project.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "project",
            "--package-only does not support --project",
            args.project.clone(),
            None,
        ));
    }
    validate_package_only_args(&args)?;
    if args.from_artifacts.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "from-artifacts",
            "--from-artifacts is for --head publish recovery; --package-only regenerates artifacts instead",
            args.from_artifacts.clone(),
            None,
        ));
    }
    if args.dry_run_args.dry_run {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "dry-run",
            "--package-only writes release artifacts and does not support --dry-run",
            None,
            Some(vec![
                "Use a temporary artifact root to inspect output: homeboy --artifact-root <dir> release <component-id> --head --package-only --tag <tag> --apply".to_string(),
            ]),
        ));
    }
    if args.bump.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "bump",
            "--package-only packages an existing tag and cannot be combined with --bump",
            args.bump.clone(),
            None,
        ));
    }
    let tag = args.tag.clone().ok_or_else(|| {
        homeboy::core::Error::validation_missing_argument(vec![
            "--tag <existing-release-tag>".to_string()
        ])
    })?;

    let result = release::package_existing_tag(
        &component_ids[0],
        args.path.clone(),
        &tag,
        args.skip_build_validation,
        readiness.map(|value| value.source.commit.as_str()),
    )?;

    Ok((
        ReleaseCommandOutput::Package(Box::new(ReleasePackageOutput {
            variant: "package",
            result,
        })),
        0,
    ))
}

fn validate_package_only_intent(
    args: &ReleaseExecuteArgs,
    component_ids: &[String],
) -> homeboy::core::Result<()> {
    if component_ids.len() != 1 {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "components",
            "--package-only supports exactly one component",
            None,
            None,
        ));
    }
    if args.project.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "project",
            "--package-only does not support --project",
            args.project.clone(),
            None,
        ));
    }
    validate_package_only_args(args)?;
    if args.from_artifacts.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument("from-artifacts", "--from-artifacts is for --head publish recovery; --package-only regenerates artifacts instead", args.from_artifacts.clone(), None));
    }
    if args.dry_run_args.dry_run {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "dry-run",
            "--package-only writes release artifacts and does not support --dry-run",
            None,
            None,
        ));
    }
    if args.bump.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "bump",
            "--package-only packages an existing tag and cannot be combined with --bump",
            args.bump.clone(),
            None,
        ));
    }
    if args.tag.is_none() {
        return Err(homeboy::core::Error::validation_missing_argument(vec![
            "--tag <existing-release-tag>".to_string(),
        ]));
    }
    Ok(())
}

fn validate_package_only_args(args: &ReleaseExecuteArgs) -> homeboy::core::Result<()> {
    if args.recover || args.retag || args.deploy || args.skip_publish {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "package-only",
            "--package-only cannot be combined with --recover, --retag, --deploy, or --skip-publish",
            None,
            None,
        ));
    }
    Ok(())
}

/// Guard `--no-github-release` as a sharp, manual override (issues #6137, #7049).
///
/// On a manual/local release of a GitHub component, suppressing the
/// reviewer-facing GitHub Release is almost never intended — the flag is too
/// easy to carry over from a tag-only / CI-publish mental model. So whenever
/// `--no-github-release` is used on a component that would otherwise get a
/// GitHub Release, require the explicit `--i-know-ci-creates-the-github-release`
/// confirmation. The error spells out how to either confirm intent or run a
/// normal release, and how to create the GitHub Release later if a tag-only
/// release was already produced.
///
/// `--dry-run` is exempt: previewing a plan with `--no-github-release` should
/// never be blocked, and the dry-run hints already explain the tag-only outcome.
fn guard_no_github_release(
    args: &ReleaseExecuteArgs,
    component_ids: &[String],
) -> homeboy::core::Result<()> {
    if !args.no_github_release {
        return Ok(());
    }
    if args.dry_run_args.dry_run {
        return Ok(());
    }

    // Only gate components that would actually get a reviewer-facing GitHub
    // Release; non-GitHub remotes never create one, so the flag is a no-op there.
    let mut gated: Vec<(&str, component::Component)> = Vec::new();
    for id in component_ids {
        match component::load(id) {
            Ok(component) if release::github_release_expected(&component) => {
                gated.push((id.as_str(), component));
            }
            // Unresolved or non-GitHub components are not gated here — the
            // downstream release flow reports load failures with full context.
            _ => {}
        }
    }

    no_github_release_guard_for_components(args, gated)
}

fn no_github_release_guard_for_components(
    args: &ReleaseExecuteArgs,
    gated: Vec<(&str, component::Component)>,
) -> homeboy::core::Result<()> {
    if !args.no_github_release || args.dry_run_args.dry_run {
        return Ok(());
    }

    if gated.is_empty() {
        return Ok(());
    }

    if args.i_know_this_is_a_manual_tag_only_release {
        return Ok(());
    }

    if args.i_know_ci_creates_the_github_release {
        let missing_evidence = gated
            .iter()
            .filter(|(_, component)| !ci_owned_github_release_evidence(component))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();

        if missing_evidence.is_empty() {
            return Ok(());
        }

        return Err(no_github_release_error(
            "no-github-release",
            &missing_evidence.join(", "),
            missing_evidence.first().copied().unwrap_or("<component>"),
            Some(
                "--i-know-ci-creates-the-github-release requires machine-checkable evidence that CI creates the GitHub Release.",
            ),
        ));
    }

    let components = gated
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>()
        .join(", ");
    let example = gated.first().map(|(id, _)| *id).unwrap_or("<component>");

    Err(no_github_release_error(
        "no-github-release",
        &components,
        example,
        None,
    ))
}

fn no_github_release_error(
    argument: &'static str,
    components: &str,
    example: &str,
    prefix: Option<&str>,
) -> homeboy::core::Error {
    let message = match prefix {
        Some(prefix) => format!(
            "{prefix} --no-github-release would suppress the reviewer-facing GitHub Release for: {components}. Drop --no-github-release for a normal manual release."
        ),
        None => format!(
            "--no-github-release is a SHARP, manual override and would suppress the reviewer-facing GitHub Release for: {components}. On a manual/local release humans expect the GitHub Release page to exist, so this is gated. Confirm only if CI (or another pipeline) creates the GitHub Release, or if you explicitly want a manual tag-only release."
        ),
    };

    homeboy::core::Error::validation_invalid_argument(
        argument,
        message,
        None,
        Some(vec![
            "If CI creates the GitHub Release, add release.github_release.owner = \"ci\" to the component config or ensure a GitHub Actions workflow contains both release-skip-github-release and a release-head finish step, then re-run with --i-know-ci-creates-the-github-release."
                .to_string(),
            "If you actually want a normal release, drop --no-github-release so the GitHub Release \
             is created."
                .to_string(),
            "If you truly want a manual tag-only release, re-run with --i-know-this-is-a-manual-tag-only-release instead of the CI-owned confirmation."
                .to_string(),
            format!(
                "If a tag-only release was already produced, create the GitHub Release later from \
                 the existing tag (same notes Homeboy generated): homeboy release {example} --head"
            ),
        ]),
    )
}

fn ci_owned_github_release_evidence(component: &component::Component) -> bool {
    if component
        .release
        .github_release
        .as_ref()
        .and_then(|config| config.owner)
        == Some(component::GithubReleaseOwner::Ci)
    {
        return true;
    }

    detected_ci_owned_github_release_workflow(Path::new(&component.local_path))
}

fn detected_ci_owned_github_release_workflow(local_path: &Path) -> bool {
    let workflows_dir = local_path.join(".github").join("workflows");
    let Ok(entries) = fs::read_dir(workflows_dir) else {
        return false;
    };

    entries.flatten().any(|entry| {
        let path = entry.path();
        let is_workflow = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| matches!(extension, "yml" | "yaml"))
            .unwrap_or(false);
        if !is_workflow {
            return false;
        }

        let Ok(content) = fs::read_to_string(path) else {
            return false;
        };

        content.contains("release-skip-github-release")
            && (content.contains("release-head") || content.contains("--head"))
            && (content.contains("release-from-artifacts") || content.contains("from-artifacts"))
    })
}

fn validate_apply_boundary(execution: &ReleaseExecutionPlan) -> homeboy::core::Result<()> {
    if !execution.requires_apply {
        return Ok(());
    }

    let risky_flags = execution.apply_risks.join(" and ");

    Err(homeboy::core::Error::validation_invalid_argument(
        "apply",
        format!(
            "Real releases with {risky_flags} require explicit --apply. Use --dry-run to preview or re-run with --apply to release."
        ),
        None,
        None,
    ))
}

/// Resolve which components to release from CLI arguments.
///
/// Priority:
/// 1. `--project <id>` + `--outdated` — components with unreleased code commits
/// 2. `--project <id>` — all components in the project that need a release
/// 3. Positional component IDs
fn resolve_component_ids(
    args: &ReleaseExecuteArgs,
    components: &[String],
) -> homeboy::core::Result<Vec<String>> {
    if let Some(ref project_id) = args.project {
        let components =
            scope::resolve_scope_component_records(&Scope::Project(project_id.into()))?;

        if components.is_empty() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "project",
                format!("Project '{}' has no components attached", project_id),
                Some(project_id.to_string()),
                None,
            ));
        }

        // Filter to components that need releasing
        let releasable: Vec<String> = components
            .iter()
            .filter(|c| {
                let state = deploy::calculate_release_state(c);
                let status = state
                    .as_ref()
                    .map(|s| s.status())
                    .unwrap_or(ReleaseStateStatus::Unknown);

                if args.outdated {
                    // --outdated: only components with unreleased code commits
                    matches!(status, ReleaseStateStatus::NeedsRelease)
                } else {
                    // Without --outdated: anything that's not clean
                    matches!(
                        status,
                        ReleaseStateStatus::NeedsRelease | ReleaseStateStatus::DocsOnly
                    )
                }
            })
            .map(|c| c.id.clone())
            .collect();

        if releasable.is_empty() {
            let filter_desc = if args.outdated {
                "with unreleased code commits"
            } else {
                "that need a release"
            };
            return Err(homeboy::core::Error::validation_invalid_argument(
                "project",
                format!("No components {} in project '{}'", filter_desc, project_id),
                Some(project_id.to_string()),
                Some(vec![format!(
                    "Check with: homeboy project status {}",
                    project_id
                )]),
            ));
        }

        homeboy::log_status!(
            "release",
            "Resolved {} component(s) from project '{}': {}",
            releasable.len(),
            project_id,
            releasable.join(", ")
        );

        return Ok(releasable);
    }

    // Positional component IDs
    if components.is_empty() {
        if let Some(path) = args.path.as_deref() {
            return match component::resolve_effective(None, Some(path), None) {
                Ok(comp) => Ok(vec![comp.id]),
                Err(_) => Err(homeboy::core::Error::validation_missing_argument(vec![
                    "component ID(s), or --project <project-id>".to_string(),
                ])),
            };
        }

        // Try CWD-based component detection
        match component::resolve_effective(None, None, None) {
            Ok(comp) => Ok(vec![comp.id]),
            Err(_) => Err(homeboy::core::Error::validation_missing_argument(vec![
                "component ID(s), or --project <project-id>".to_string(),
            ])),
        }
    } else {
        Ok(components.to_vec())
    }
}

/// Validate explicit positional batches before release setup can execute any
/// one target. Single targets retain `--path` portable-config resolution.
fn validate_positional_component_ids(
    args: &ReleaseExecuteArgs,
    component_ids: &[String],
) -> homeboy::core::Result<()> {
    // `--single-push` also takes directories and reports each target that does
    // not resolve as its own failure.
    if args.project.is_some() || args.components.len() < 2 || args.single_push {
        return Ok(());
    }

    for component_id in component_ids {
        component::load(component_id).map_err(|error| {
            error.with_hint(
                "Release inspection commands use a verb before the component ID: \
                 homeboy release changes <component-id>, homeboy release gap <component-id>, \
                 homeboy release contains <component-id> <commit>, or \
                 homeboy release readiness list <component-id>.",
            )
        })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// The record store for the isolated home each test below installs.
    ///
    /// `with_isolated_home` establishes the home; this binds a store to it once,
    /// the same way the release boundary binds one for a whole command (#7505).
    fn test_store() -> release::operation_record::OperationRecordStore {
        release::operation_record::OperationRecordStore::in_roots(
            &homeboy::core::paths::PathRoots::from_environment().expect("path roots"),
        )
    }

    fn args(components: &[&str]) -> ReleaseExecuteArgs {
        ReleaseExecuteArgs {
            components: components.iter().map(|value| value.to_string()).collect(),
            project: None,
            outdated: false,
            path: None,
            preflight_runner: None,
            preflight_placement: ReleasePreflightPlacementArg::Local,
            dry_run_args: DryRunArgs { dry_run: true },
            full: false,
            apply: false,
            deploy: false,
            recover: false,
            repair_changelog_history: Vec::new(),
            owner_run_ref: None,
            retag: false,
            head: false,
            single_push: false,
            protected_branch: false,
            exact: false,
            prepare_only: false,
            push_prepared: None,
            from_artifacts: None,
            package_only: false,
            tag: None,
            skip_checks: None,
            skip_build_validation: false,
            bump: None,
            force_lower_bump: false,
            skip_publish: false,
            no_github_release: false,
            i_know_ci_creates_the_github_release: false,
            i_know_this_is_a_manual_tag_only_release: false,
            git_identity: None,
            cascade: false,
            cascade_plan: None,
        }
    }

    #[test]
    fn artifact_source_authority_notes_prefer_explicit_then_cwd_then_component() {
        let current = tempfile::tempdir().expect("current directory");
        let component = tempfile::tempdir().expect("component directory");
        let cwd_notes = current.path().join(release::release_notes_path("v1.2.3"));
        let component_notes = component.path().join(release::release_notes_path("v1.2.3"));
        let select = |explicit: Option<&str>| {
            select_artifact_source_authority_release_notes(
                explicit,
                Some(current.path()),
                Some(component.path()),
                "v1.2.3",
            )
        };

        std::fs::create_dir_all(component_notes.parent().unwrap()).expect("build dir");
        std::fs::write(&component_notes, "exact body").expect("component notes");
        assert_eq!(select(None), Some(component_notes.clone()));

        std::fs::create_dir_all(cwd_notes.parent().unwrap()).expect("build dir");
        std::fs::write(&cwd_notes, "exact body").expect("cwd notes");
        assert_eq!(select(None), Some(cwd_notes));

        let explicit = current.path().join("provided.md");
        assert_eq!(select(Some(explicit.to_str().unwrap())), Some(explicit));
    }

    #[test]
    fn invalid_positional_component_prevents_valid_batch_target_execution() {
        homeboy::core::test_support::with_isolated_home(|home| {
            let component_path = home.path().join("homeboy");
            std::fs::create_dir_all(&component_path).expect("component directory");
            std::fs::write(
                component_path.join("homeboy.json"),
                r#"{"id":"homeboy","remote_path":"homeboy"}"#,
            )
            .expect("portable component config");
            component::write_standalone_registration(&component::Component::new(
                "homeboy".to_string(),
                component_path.to_string_lossy().to_string(),
                "homeboy".to_string(),
                None,
            ))
            .expect("component registration");

            let error = match run_execute(args(&["inspect", "homeboy"])) {
                Ok(_) => panic!("an unknown batch target must fail before homeboy releases"),
                Err(error) => error,
            };

            assert_eq!(error.code.as_str(), "component.not_found");
            assert_eq!(error.details["id"], "inspect");
            assert!(error.hints.iter().any(|hint| hint
                .message
                .contains("homeboy release changes <component-id>")));
        });
    }

    #[test]
    fn single_positional_component_with_path_allows_portable_config_fallback() {
        homeboy::core::test_support::with_isolated_home(|home| {
            let component_path = home.path().join("portable");
            std::fs::create_dir_all(&component_path).expect("component directory");
            std::fs::write(
                component_path.join("homeboy.json"),
                r#"{"id":"portable","remote_path":"portable"}"#,
            )
            .expect("portable component config");
            let mut release_args = args(&["portable"]);
            release_args.path = Some(component_path.to_string_lossy().to_string());
            let component_ids =
                resolve_component_ids(&release_args, &release_args.components).expect("target");

            assert!(component::load("portable").is_err());
            assert_eq!(
                component::resolve_effective(Some("portable"), release_args.path.as_deref(), None,)
                    .expect("portable fallback")
                    .id,
                "portable"
            );
            validate_positional_component_ids(&release_args, &component_ids)
                .expect("single portable target remains valid");
        });
    }

    #[test]
    fn resolve_skip_checks_distinguishes_absent_bare_granular_and_unknown() {
        let resolve = |skip_checks: Option<Vec<&str>>| {
            let mut release_args = args(&["fixture"]);
            release_args.skip_checks =
                skip_checks.map(|values| values.iter().map(|value| value.to_string()).collect());
            release_args.resolve_skip_checks()
        };

        assert_eq!(resolve(None).unwrap(), (false, Vec::new()));
        assert_eq!(resolve(Some(Vec::new())).unwrap(), (true, Vec::new()));
        assert_eq!(
            resolve(Some(vec!["lint", "tests", "test"])).unwrap(),
            (false, vec!["lint".to_string(), "test".to_string()])
        );

        let err = resolve(Some(vec!["bogus"])).expect_err("unknown check rejected");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.to_string().contains("Unknown check 'bogus'"));
    }

    #[test]
    fn apply_boundary_guards_risky_real_releases_only() {
        let real = |configure: fn(&mut ReleaseExecuteArgs)| {
            let mut release_args = args(&["fixture"]);
            release_args.dry_run_args.dry_run = false;
            configure(&mut release_args);
            release_args
        };
        // (args, bare --skip-checks, expected error fragment)
        let cases: Vec<(ReleaseExecuteArgs, bool, Option<&str>)> = vec![
            (
                real(|a| a.head = true),
                false,
                Some("Real releases with --head require explicit --apply"),
            ),
            (
                real(|a| {
                    a.package_only = true;
                    a.tag = Some("v1.2.3".to_string());
                }),
                false,
                Some("Real releases with --package-only require explicit --apply"),
            ),
            (
                real(|_| {}),
                true,
                Some("Real releases with bare --skip-checks require explicit --apply"),
            ),
            // granular skip-checks is not guarded
            (real(|_| {}), false, None),
            // dry-run may preview a risky mode
            (
                {
                    let mut release_args = args(&["fixture"]);
                    release_args.head = true;
                    release_args
                },
                false,
                None,
            ),
            // --apply confirms a risky mode
            (
                real(|a| {
                    a.recover = true;
                    a.retag = true;
                    a.apply = true;
                }),
                false,
                None,
            ),
        ];

        for (release_args, skip_all, expected) in cases {
            let result = validate_apply_boundary(&release_args.execution_plan(skip_all));
            match expected {
                Some(fragment) => assert!(
                    result
                        .expect_err("apply required")
                        .message
                        .contains(fragment),
                    "{fragment}"
                ),
                None => result.expect("apply not required"),
            }
        }
    }

    #[test]
    fn package_only_requires_tag() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.package_only = true;
        args.apply = true;

        let err = match run_package_only(args, &["fixture".to_string()], None) {
            Ok(_) => panic!("package-only requires an explicit tag"),
            Err(err) => err,
        };

        assert_eq!(err.code.as_str(), "validation.missing_argument");
        assert_eq!(err.details["args"][0], "--tag <existing-release-tag>");
    }

    #[test]
    fn package_only_accepts_head_but_rejects_publish_modes() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.package_only = true;
        args.apply = true;
        args.head = true;
        args.tag = Some("v1.2.3".to_string());

        validate_package_only_args(&args)
            .expect("--head confirms package-only recovery against the tagged HEAD");

        args.deploy = true;
        let err = validate_package_only_args(&args).expect_err("deploy remains mutually exclusive");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("--package-only cannot be combined"));
    }

    #[test]
    fn retag_requires_recover_even_when_apply_is_present() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.retag = true;
        args.apply = true;

        let err = match run_execute(args) {
            Err(err) => err,
            Ok(_) => panic!("retag without recover must be rejected"),
        };
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("requires --recover"));
    }

    #[test]
    fn no_github_release_guard_is_inert_without_flag_in_dry_run_or_for_unknown_components() {
        let unknown = "definitely-not-a-real-component-xyz";
        let mut absent = args(&[unknown]);
        absent.dry_run_args.dry_run = false;
        let mut dry_run = args(&[unknown]);
        dry_run.no_github_release = true;
        let mut unresolvable = args(&[unknown]);
        unresolvable.dry_run_args.dry_run = false;
        unresolvable.no_github_release = true;

        for release_args in [absent, dry_run, unresolvable] {
            guard_no_github_release(&release_args, &[unknown.to_string()])
                .expect("guard does not gate this invocation");
        }
    }

    fn github_component(local_path: &std::path::Path) -> component::Component {
        let mut component = component::Component::new(
            "fixture".to_string(),
            local_path.to_string_lossy().into_owned(),
            String::new(),
            None,
        );
        component.remote_url = Some("https://github.com/Extra-Chill/fixture.git".to_string());
        component
    }

    #[test]
    fn no_github_release_ci_confirmation_requires_evidence() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.no_github_release = true;
        args.i_know_ci_creates_the_github_release = true;
        let temp = tempfile::tempdir().expect("tempdir");
        let component = github_component(temp.path());

        let err = no_github_release_guard_for_components(&args, vec![("fixture", component)])
            .expect_err("CI-owned confirmation requires evidence");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err
            .message
            .contains("requires machine-checkable evidence that CI creates the GitHub Release"));
        assert!(err.message.contains("Drop --no-github-release"));
    }

    #[test]
    fn no_github_release_guard_passes_with_configured_ci_ownership() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.no_github_release = true;
        args.i_know_ci_creates_the_github_release = true;
        let temp = tempfile::tempdir().expect("tempdir");
        let mut component = github_component(temp.path());
        component.release.github_release = Some(component::ComponentGithubReleaseConfig {
            owner: Some(component::GithubReleaseOwner::Ci),
        });

        no_github_release_guard_for_components(&args, vec![("fixture", component)])
            .expect("configured CI ownership satisfies the guard");
    }

    #[test]
    fn no_github_release_guard_passes_with_detected_ci_ownership() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.no_github_release = true;
        args.i_know_ci_creates_the_github_release = true;
        let temp = tempfile::tempdir().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflow dir");
        std::fs::write(
            workflows.join("release.yml"),
            r#"
jobs:
  prepare:
    steps:
      - uses: Extra-Chill/homeboy-action@v2
        with:
          release-skip-github-release: 'true'
  host:
    steps:
      - uses: Extra-Chill/homeboy-action@v2
        with:
          release-head: 'true'
          release-from-artifacts: artifacts
"#,
        )
        .expect("workflow fixture");
        let component = github_component(temp.path());

        no_github_release_guard_for_components(&args, vec![("fixture", component)])
            .expect("detected CI ownership satisfies the guard");
    }

    #[test]
    fn no_github_release_guard_passes_with_manual_tag_only_confirmation() {
        let mut args = args(&["fixture"]);
        args.dry_run_args.dry_run = false;
        args.no_github_release = true;
        args.i_know_this_is_a_manual_tag_only_release = true;
        let temp = tempfile::tempdir().expect("tempdir");
        let component = github_component(temp.path());

        no_github_release_guard_for_components(&args, vec![("fixture", component)]).expect(
            "manual tag-only confirmation satisfies the guard without implying CI ownership",
        );
    }

    #[test]
    fn recovered_git_state_surfaces_publication_continuation_in_json_envelope() {
        let continuation = "homeboy release fixture --head --skip-checks --apply".to_string();
        let result = ReleaseCommandResult {
            component_id: "fixture".to_string(),
            status: "git_recovered".to_string(),
            phase: ReleasePhase::Recover,
            bump_type: "recover".to_string(),
            dry_run: false,
            releasable_commits: 0,
            new_version: None,
            tag: Some("v1.2.3".to_string()),
            skipped_reason: None,
            plan: None,
            run: None,
            deployment: None,
            continuation_command: Some(continuation.clone()),
            release_summary: vec!["Git state recovered; publication is incomplete".to_string()],
            changelog_history_recovery: None,
            readiness: None,
            ci_release: None,
            commit_plan: None,
        };
        let output = ReleaseOutput {
            variant: "single",
            actionable: release_actionable_metadata(&result),
            result,
            workspace: None,
        };
        let data = serde_json::to_value(output).expect("serialize release result");
        let response = crate::commands::utils::response::cli_response_for_json_result_for_command(
            &Ok(data),
            4,
            "release",
            None,
        );
        let value = serde_json::to_value(response).expect("serialize command envelope");

        assert!(!value["success"].as_bool().expect("success boolean"));
        assert_eq!(value["data"]["result"]["status"], "git_recovered");
        assert_eq!(value["next_actions"][0]["command"], continuation);
    }

    #[test]
    fn portable_child_projection_retains_remote_runner_and_durable_evidence() {
        let child: PortableReviewChildEnvelope = serde_json::from_value(serde_json::json!({
            "success": true,
            "run": { "id": "review-run-7", "location": "lab-runner-7" },
            "refs": { "runs": [{ "id": "review-run-7" }] },
            "evidence": [{ "uri": "runner-artifact://lab-runner-7/review.json" }],
            "data": {
                "release_readiness": {
                    "gate": "lint",
                    "requested_source_commit": "frozen-source",
                    "source_commit": "frozen-source",
                    "runner_id": "lab-runner-7",
                    "provenance": {
                        "dependencies": { "fixture-dependency": "child-locked-sha" },
                        "extensions": { "fixture-extension": "sha256:child-manifest" }
                    }
                }
            }
        }))
        .expect("stable child result");

        let projected = child
            .project(true, "frozen-source", "lint")
            .expect("valid child");

        assert!(projected.passed);
        assert_eq!(projected.runner_id.as_deref(), Some("lab-runner-7"));
        let provenance = projected.provenance.expect("child provenance");
        assert_eq!(
            provenance.dependencies["fixture-dependency"],
            "child-locked-sha"
        );
        assert_eq!(
            provenance.extensions["fixture-extension"],
            "sha256:child-manifest"
        );
        assert_eq!(
            projected.evidence_refs,
            vec![
                "run://review-run-7".to_string(),
                "runner-artifact://lab-runner-7/review.json".to_string(),
            ]
        );
    }

    fn valid_child_evidence() -> PortableChildReadinessEvidence {
        PortableChildReadinessEvidence {
            gate: "lint".to_string(),
            requested_source_commit: "frozen-source".to_string(),
            source_commit: "frozen-source".to_string(),
            runner_id: Some("lab-runner".to_string()),
            provenance: ReleaseReadinessProvenance {
                dependencies: std::collections::BTreeMap::from([(
                    "dependency".to_string(),
                    "locked-sha".to_string(),
                )]),
                extensions: Default::default(),
            },
        }
    }

    #[test]
    fn portable_child_success_rejects_incomplete_or_mismatched_evidence() {
        let durable = vec!["run://1".to_string()];
        let cases: [(fn(&mut PortableChildReadinessEvidence), &[String]); 6] = [
            (|child| child.source_commit.clear(), &durable),
            (
                |child| child.source_commit = "other-source".to_string(),
                &durable,
            ),
            (|child| child.runner_id = None, &durable),
            (|_| {}, &[]),
            (|child| child.provenance = Default::default(), &durable),
            (|child| child.gate = "test".to_string(), &durable),
        ];
        for (index, (mutate, evidence)) in cases.into_iter().enumerate() {
            let mut child = valid_child_evidence();
            mutate(&mut child);
            assert!(
                validate_portable_child_success(&child, "frozen-source", "lint", evidence).is_err(),
                "case {index} must be rejected"
            );
        }
        validate_portable_child_success(&valid_child_evidence(), "frozen-source", "lint", &durable)
            .expect("complete evidence is accepted");
    }

    fn finalized_record(
        owner_run_ref: &str,
        operation: &str,
    ) -> release::operation_record::OperationRecord {
        release::operation_record::OperationRecord {
            owner_run_ref: owner_run_ref.to_string(),
            operation: operation.to_string(),
            subject: "fixture".to_string(),
            provider: "lab".to_string(),
            handle: "commit".to_string(),
            path: None,
            source_sha: "commit".to_string(),
            cleanup_policy: "retain".to_string(),
            lifecycle_state: "finalized".to_string(),
            terminal_disposition: Some("succeeded".to_string()),
            finalization_status: "completed".to_string(),
            finalization_lease: None,
            finalization_lease_started_ms: None,
            attempt_count: 1,
            mutation_attempted: false,
            continuation_evidence: Vec::new(),
            attributes: Default::default(),
        }
    }

    #[test]
    fn readiness_show_resolves_operation_reference_for_operators() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let record = finalized_record("release-readiness-operator-test", "release_readiness");
            test_store().create(&record).expect("record");
            let (output, exit_code) = run(ReleaseArgs {
                command: Some(ReleaseSubcommand::Readiness(ReleaseReadinessArgs {
                    command: ReleaseReadinessCommand::Show {
                        reference: format!("operation://{}", record.owner_run_ref),
                    },
                })),
                execute: args(&[]),
            })
            .expect("show readiness");
            assert_eq!(exit_code, 0);
            let ReleaseCommandOutput::ReadinessShow(output) = output else {
                panic!("expected readiness show output");
            };
            assert_eq!(output.record.owner_run_ref, record.owner_run_ref);
        });
    }

    #[test]
    fn readiness_show_rejects_non_readiness_operation_records() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let record = finalized_record("not-readiness", "provider_workspace");
            test_store().create(&record).expect("record");
            let error = match run(ReleaseArgs {
                command: Some(ReleaseSubcommand::Readiness(ReleaseReadinessArgs {
                    command: ReleaseReadinessCommand::Show {
                        reference: record.owner_run_ref,
                    },
                })),
                execute: args(&[]),
            }) {
                Ok(_) => panic!("non-readiness records are rejected"),
                Err(error) => error,
            };
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
        });
    }

    struct RecordingPortableDispatcher {
        calls: RefCell<Vec<String>>,
        failing_gate: Option<&'static str>,
    }

    impl PortableStageDispatcher for RecordingPortableDispatcher {
        fn dispatch(
            &self,
            request: PortableStageRequest<'_>,
        ) -> homeboy::core::Result<PortableStageChildResult> {
            self.calls.borrow_mut().push(request.gate.to_string());
            if self.failing_gate == Some(request.gate) {
                return Err(homeboy::core::Error::internal_unexpected(format!(
                    "{} dispatcher unavailable",
                    request.gate
                )));
            }
            Ok(PortableStageChildResult {
                passed: true,
                runner_id: Some("test-runner".to_string()),
                evidence_refs: vec![format!("evidence://{}", request.gate)],
                provenance: Some(ReleaseReadinessProvenance {
                    dependencies: std::collections::BTreeMap::from([(
                        "fixture".to_string(),
                        "locked".to_string(),
                    )]),
                    extensions: Default::default(),
                }),
                failure: None,
            })
        }
    }

    fn portable_preflight_fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(temp.path())
                .try_execute(args)
                .expect("run git");
            assert!(output.status.success(), "git {:?} failed", args);
        };
        run(&["init", "-q", "--initial-branch", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(
            temp.path().join("homeboy.json"),
            r#"{
                "id": "fixture",
                "components": { "fixture": { "type": "fixture", "path": "." } }
            }"#,
        )
        .expect("write config");
        std::fs::write(temp.path().join("README.md"), "fixture\n").expect("write fixture");
        run(&["add", "."]);
        run(&["commit", "-qm", "initial"]);
        temp
    }

    fn portable_preflight_args(path: &std::path::Path) -> ReleaseExecuteArgs {
        let mut args = args(&["fixture"]);
        args.path = Some(path.to_string_lossy().to_string());
        args.preflight_placement = ReleasePreflightPlacementArg::Lab;
        args
    }

    #[test]
    fn portable_preflight_does_not_dispatch_skipped_stages() {
        let temp = portable_preflight_fixture();
        let dispatcher = RecordingPortableDispatcher {
            calls: RefCell::new(Vec::new()),
            failing_gate: None,
        };

        let readiness = run_portable_preflight_with(
            &dispatcher,
            &portable_preflight_args(temp.path()),
            "fixture",
            false,
            &["lint".to_string()],
        )
        .expect("preflight should complete")
        .expect("lab preflight is enabled");

        assert_eq!(*dispatcher.calls.borrow(), vec!["test"]);
        assert_eq!(readiness.gate_results[0].gate, "lint");
        assert_eq!(readiness.gate_results[0].status, "skipped");
        assert!(release::readiness_is_valid(&readiness));
    }

    #[test]
    fn portable_dispatch_error_is_a_failed_gate_and_later_gates_run() {
        let temp = portable_preflight_fixture();
        let dispatcher = RecordingPortableDispatcher {
            calls: RefCell::new(Vec::new()),
            failing_gate: Some("lint"),
        };

        let readiness = run_portable_preflight_with(
            &dispatcher,
            &portable_preflight_args(temp.path()),
            "fixture",
            false,
            &[],
        )
        .expect("dispatch failure is retained as a gate result")
        .expect("lab preflight is enabled");

        assert_eq!(*dispatcher.calls.borrow(), vec!["lint", "test"]);
        let lint = readiness
            .gate_results
            .iter()
            .find(|gate| gate.gate == "lint")
            .expect("lint result");
        assert_eq!(lint.status, "failed");
        assert!(lint
            .reason
            .as_deref()
            .expect("failure reason")
            .contains("dispatcher unavailable"));
        assert!(readiness
            .gate_results
            .iter()
            .any(|gate| gate.gate == "test" && gate.status == "passed"));
    }

    #[test]
    fn portable_preflight_bare_skip_checks_dispatches_no_remote_gates() {
        let temp = portable_preflight_fixture();
        let dispatcher = RecordingPortableDispatcher {
            calls: RefCell::new(Vec::new()),
            failing_gate: None,
        };

        let readiness = run_portable_preflight_with(
            &dispatcher,
            &portable_preflight_args(temp.path()),
            "fixture",
            true,
            &[],
        )
        .expect("preflight should complete")
        .expect("lab preflight is enabled");

        assert!(dispatcher.calls.borrow().is_empty());
        assert!(readiness
            .gate_results
            .iter()
            .filter(|gate| ["lint", "test"].contains(&gate.gate.as_str()))
            .all(|gate| gate.status == "skipped"));
    }

    #[test]
    fn portable_preflight_retains_child_provenance_not_controller_state() {
        let temp = portable_preflight_fixture();
        let child_provenance = ReleaseReadinessProvenance {
            dependencies: std::collections::BTreeMap::from([(
                "fixture-dependency".to_string(),
                "child-locked-sha".to_string(),
            )]),
            extensions: std::collections::BTreeMap::from([(
                "fixture-extension".to_string(),
                "sha256:child-manifest".to_string(),
            )]),
        };
        struct ProvenanceDispatcher(ReleaseReadinessProvenance);
        impl PortableStageDispatcher for ProvenanceDispatcher {
            fn dispatch(
                &self,
                _request: PortableStageRequest<'_>,
            ) -> homeboy::core::Result<PortableStageChildResult> {
                Ok(PortableStageChildResult {
                    passed: true,
                    runner_id: Some("lab".to_string()),
                    evidence_refs: Vec::new(),
                    provenance: Some(self.0.clone()),
                    failure: None,
                })
            }
        }

        let readiness = run_portable_preflight_with(
            &ProvenanceDispatcher(child_provenance.clone()),
            &portable_preflight_args(temp.path()),
            "fixture",
            false,
            &[],
        )
        .expect("preflight should complete")
        .expect("lab preflight is enabled");

        let controller_component = component::resolve_effective(
            Some("fixture"),
            Some(temp.path().to_string_lossy().as_ref()),
            None,
        )
        .expect("controller component");
        let controller_provenance =
            release::readiness_provenance(&controller_component).expect("controller provenance");
        assert_ne!(controller_provenance, child_provenance);
        assert_eq!(readiness.provenance, child_provenance);
        assert!(readiness
            .gate_results
            .iter()
            .filter(|gate| gate.status == "passed")
            .all(|gate| gate.provenance.as_ref() == Some(&child_provenance)));
    }

    #[test]
    fn portable_preflight_accepts_routed_child_output() {
        use homeboy::core::{lab_offload, lab_routing, plan};

        const FIXTURE: &str = "HOMEBOY_TEST_PORTABLE_REVIEW_ROUTE";
        if std::env::var_os(FIXTURE).is_none() {
            // The Lab provider registry is global; install the fixture only in
            // a process dedicated to this test.
            let test = concat!(
                module_path!(),
                "::portable_preflight_accepts_routed_child_output"
            );
            let test = test.split_once("::").unwrap().1;
            let result = homeboy::core::test_support::run_child_test(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test])
                    .env(FIXTURE, "1"),
                test,
            );
            assert!(result.status.success(), "{result:?}");
            return;
        }

        struct RunnerFixture;
        impl lab_offload::LabOffloadProvider for RunnerFixture {
            fn execute_lab_offload(
                &self,
                request: lab_routing::LabRoutingRequest<'_>,
            ) -> homeboy::core::Result<lab_offload::LabOffloadOutcome> {
                assert!(request.output_file_requested);
                assert!(!request.detach_after_handoff);
                let stdout = serde_json::json!({
                    "schema": "homeboy/command-result/v3",
                    "command": "review",
                    "operation": "test",
                    "success": true,
                    "exit_code": 0,
                    "run": {"id": "portable-test"},
                    "data": {"release_readiness": {
                        "gate": "test",
                        "requested_source_commit": "source",
                        "source_commit": "source",
                        "runner_id": "homeboy-lab",
                        "provenance": {"dependencies": {"fixture": "locked"}}
                    }}
                })
                .to_string();
                Ok(lab_offload::LabOffloadOutcome::Offloaded {
                    plan: plan::HomeboyPlan::for_description(
                        plan::PlanKind::LabOffload,
                        "review test fixture",
                    ),
                    stdout,
                    stderr: String::new(),
                    exit_code: 0,
                    output_file_content: None,
                })
            }
        }

        let output = tempfile::NamedTempFile::new().expect("output file");
        let path = output.path().to_str().unwrap();
        let placement = crate::cli_surface::Placement::Lab;
        let runner = Some("homeboy-lab");
        lab_offload::register_lab_offload_provider(std::sync::Arc::new(RunnerFixture));
        let outcome = lab_routing::dispatch_lab_offload(
            lab_routing::LabRoutingRequest {
                placement_decision: lab_routing::compatibility_placement_decision(
                    placement, runner, false,
                ),
                command: None,
                normalized_args: &[],
                explicit_runner: runner,
                placement,
                allow_local_fallback: false,
                allow_dirty_lab_workspace: false,
                skip_deps_hydration: false,
                delete_workspace_on_failure: false,
                capture_patch: false,
                mutation_flag: None,
                timeout: None,
                placement_outcome_target: None,
                detach_after_handoff: false,
                output_file_requested: true,
                read_only_polling: false,
                local_output_file: Some(path),
                durable_agent_task_plan: None,
                durable_run_id: None,
                source_path: None,
                expected_source_snapshot_identity: None,
                verified_cook_baseline: None,
                require_controller_git_bundle: false,
                job_overrides: Default::default(),
            },
            runner,
        )
        .expect("route review test");
        let lab_routing::LabRouteOutcome::Offloaded(routed) = outcome else {
            panic!("expected terminal Lab output");
        };
        assert!(!routed.stdout.contains("release_readiness"));
        homeboy::core::io::output_file::write_output_file(
            path,
            routed
                .output_file_content
                .as_deref()
                .unwrap_or(&routed.stdout),
        )
        .unwrap();
        let envelope = read_portable_review_child_envelope(output.path(), "test", b"").unwrap();
        let projected = envelope
            .project(routed.exit_code == 0, "source", "test")
            .unwrap();
        assert!(projected.passed);
        assert_eq!(projected.runner_id.as_deref(), runner);
        assert_eq!(projected.evidence_refs, ["run://portable-test"]);
    }

    #[test]
    fn portable_preflight_projects_child_failure_without_readiness() {
        for (process_passed, success, exit_code, data) in [
            (
                false,
                true,
                0,
                serde_json::json!({"test_counts": {"failed": 1}}),
            ),
            (true, false, 0, serde_json::Value::Null),
            (
                true,
                true,
                1,
                serde_json::json!({"release_readiness": {"gate": "test"}}),
            ),
        ] {
            let envelope: PortableReviewChildEnvelope = serde_json::from_value(serde_json::json!({
                "schema": "homeboy/command-result/v3",
                "success": success,
                "exit_code": exit_code,
                "summary": "PHPUnit could not start: wp-codebox not found",
                "run": {"id": "failed-review"},
                "artifacts": [{"uri": "runner-artifact://homeboy-lab/test.log"}],
                "data": data,
            }))
            .expect("read failed child envelope");
            let child = envelope
                .project(process_passed, "source", "test")
                .expect("project failed child");
            assert!(!child.passed);
            assert_eq!(
                child.failure.as_deref(),
                Some("PHPUnit could not start: wp-codebox not found")
            );
            assert_eq!(
                child.evidence_refs,
                [
                    "run://failed-review",
                    "runner-artifact://homeboy-lab/test.log"
                ]
            );
            assert!(child.provenance.is_none());
        }
    }

    #[test]
    fn portable_preflight_rejects_success_without_readiness() {
        let envelope: PortableReviewChildEnvelope = serde_json::from_value(serde_json::json!({
            "success": true,
            "data": {"test_counts": {"failed": 0}},
        }))
        .expect("read child envelope");
        let error = envelope
            .project(true, "source", "test")
            .expect_err("success must prove readiness");
        assert!(error
            .message
            .contains("without valid typed readiness evidence"));
    }

    #[test]
    fn portable_preflight_fails_closed_for_missing_or_invalid_structured_output() {
        let directory = tempfile::tempdir().expect("tempdir");
        let missing = match read_portable_review_child_envelope(
            &directory.path().join("missing.json"),
            "lint",
            b"diagnostic",
        ) {
            Ok(_) => panic!("missing output must fail"),
            Err(error) => error,
        };
        assert!(missing.message.contains("no structured command-result"));

        let invalid_path = directory.path().join("invalid.json");
        std::fs::write(&invalid_path, "progress before JSON\n{not-json}")
            .expect("write invalid output");
        let invalid =
            match read_portable_review_child_envelope(&invalid_path, "lint", b"diagnostic") {
                Ok(_) => panic!("invalid output must fail"),
                Err(error) => error,
            };
        assert!(invalid
            .message
            .contains("invalid structured command-result JSON"));
    }
}
