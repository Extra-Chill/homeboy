//! Review command — scoped lint + test umbrella.
//!
//! `homeboy review --changed-since=<ref>` runs the same scoped checks a CI
//! reviewer would run on a PR diff, fanning out to the existing
//! `lint` and `test` commands and collapsing their structured
//! results into a single consolidated report.
//!
//! Review resolves a shared changeset, runs the stages in order, and assembles
//! the consolidated output envelope.
//!
//! See: https://github.com/Extra-Chill/homeboy/issues/1500

use clap::{Args, Subcommand};
use homeboy::core::ci_profile::{self, CiRunSelection};
use homeboy::core::engine::execution_context::{self, ResolveOptions};
use homeboy::core::git;
use homeboy::core::observation::ObservationStore;
use homeboy::core::plan::PlanStep;
use homeboy::core::quality::{build_quality_plan, QualityPlanOptions};
use homeboy_core::extension::lint::LintCommandOutput;
use homeboy_core::extension::test::TestCommandOutput;
use homeboy_engine_primitives::phase_timing::{capture_spans, PhaseTimer};
use homeboy_release::release::{changelog, version};
use homeboy_review::review::{
    self, ReviewArtifactFindings, ReviewCommandOutput, ReviewOutputInput, ReviewService,
    ReviewStage, ReviewStages,
};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::parse_key_val;
use super::utils::args::{
    BaselineArgs, ChangedScopeArgs, ChangedSinceArgs, ExtensionOverrideArgs, LabChangedScopeArgs,
    PositionalComponentArgs,
};
use super::utils::response::actionable_metadata_value_for_run_ref;
use super::{build, ci, lint, test, CmdResult};
use crate::command_contract::{LabCommandContract, REVIEW_LAB_LABEL};
use crate::core::io::output_file::{write_output_file_atomically, OutputWriteOptions};

#[cfg(all(test, unix))]
mod ai_tests;
mod batch;
mod host_only;
mod observation;
pub(super) mod raw_output;
pub(crate) mod workflow_test;

const DETACHED_REVIEW_RUN_ID_ENV: &str = "HOMEBOY_DETACHED_REVIEW_RUN_ID";
const DETACHED_OWNERSHIP_TRANSFER_DEADLINE: Duration = Duration::from_secs(5);
const REVIEW_PREFLIGHT_DEADLINE: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy)]
struct ReviewPreflightDeadline {
    expires_at: Instant,
}

impl ReviewPreflightDeadline {
    fn start() -> Self {
        Self {
            expires_at: Instant::now() + REVIEW_PREFLIGHT_DEADLINE,
        }
    }

    fn start_test() -> Self {
        use homeboy_engine_primitives::test_execution::REVIEW_TEST_DEADLINE_ENV;

        let now = Instant::now();
        let expires_at = std::env::var(REVIEW_TEST_DEADLINE_ENV)
            .ok()
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .filter(|&seconds| seconds > 0)
            .and_then(|seconds| now.checked_add(Duration::from_secs(seconds)))
            .unwrap_or(now + REVIEW_PREFLIGHT_DEADLINE);
        Self { expires_at }
    }

    fn remaining(self, phase: &str) -> homeboy::core::Result<Duration> {
        let remaining = self.expires_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(homeboy::core::Error::internal_unexpected(format!(
                "review preflight/setup deadline exceeded during {phase}"
            )));
        }
        Ok(remaining)
    }

    fn run<T, F>(self, phase: &str, operation: F) -> homeboy::core::Result<T>
    where
        F: FnOnce() -> homeboy::core::Result<T>,
    {
        self.remaining(phase)?;
        let result = operation()?;
        self.remaining(phase)?;
        Ok(result)
    }
}

#[derive(Args)]
pub struct ReviewArgs {
    #[command(subcommand)]
    pub command: Option<ReviewCommand>,

    /// Attach to an already-persisted review run instead of starting another
    /// lint/test execution.
    #[arg(long, value_name = "RUN_ID")]
    pub run_id: Option<String>,

    #[command(flatten)]
    pub comp: PositionalComponentArgs,

    #[command(flatten)]
    pub extension_override: ExtensionOverrideArgs,

    // Changed-file scoping for the whole umbrella. Shared changed-scope
    // group (#11140) — the identical declaration each phase subcommand
    // flattens, so `review --changed-since` and `review lint --changed-since`
    // can no longer drift apart.
    //
    // Lint reuses the precomputed working-tree file set for `--changed-only`;
    // test still runs against the full component.
    #[command(flatten)]
    pub changed: ChangedScopeArgs,

    /// Show compact summary instead of full per-stage output
    #[arg(long)]
    pub summary: bool,

    /// Run an extension-declared CI profile as an additional review gate.
    #[arg(long, value_name = "ID")]
    pub ci_profile: Option<String>,

    /// Add the linked extension's independent advisory AI review.
    #[arg(long)]
    pub ai: bool,

    /// Maximum independent reviewer runtime in seconds.
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub ai_timeout_seconds: u64,

    /// Output format. Default JSON envelope; `--report=pr-comment` emits a
    /// markdown PR-comment section instead, suitable for piping to
    /// `homeboy git pr comment --body-file`.
    #[arg(
        long,
        value_name = "FORMAT",
        value_parser = ["pr-comment"]
    )]
    pub report: Option<String>,

    /// Action-level banner rendered above the PR-comment scope line.
    /// Repeatable as `--banner key=value`.
    #[arg(
        long,
        value_name = "KEY=VALUE",
        value_parser = parse_key_val
    )]
    pub banner: Vec<(String, String)>,

    #[command(flatten)]
    pub baseline_args: BaselineArgs,
}

#[derive(Subcommand)]
pub enum ReviewCommand {
    /// Gate an ordered batch of pull requests together, without publishing
    Batch(batch::BatchArgs),
    /// Review a committed candidate with an operator-installed AI reviewer
    Ai(ReviewAiArgs),
    /// Lint a component
    Lint(lint::LintArgs),
    /// Run tests for a component
    Test(test::TestArgs),
    /// Run a local build quality gate for a component
    Build(build::BuildArgs),
    /// Inspect CI reproduction profiles and discovered CI surfaces
    Ci(ci::CiArgs),
}

/// Typed portable-release evidence emitted by a review child after its stage
/// executes in the selected checkout.
#[derive(Serialize)]
struct ReviewChildReadinessEvidence {
    gate: String,
    requested_source_commit: String,
    source_commit: String,
    runner_id: Option<String>,
    provenance: homeboy_release::release::ReleaseReadinessProvenance,
}

impl ReviewCommand {
    fn lab_label(&self) -> &'static str {
        match self {
            Self::Ai(_) => "review ai",
            Self::Batch(_) => "review batch",
            Self::Lint(_) => "review lint",
            Self::Test(_) => "review test",
            Self::Build(_) => "review build",
            Self::Ci(_) => "review ci",
        }
    }
}

#[derive(Args)]
pub struct ReviewAiArgs {
    #[command(flatten)]
    pub comp: PositionalComponentArgs,
    #[command(flatten)]
    pub changed: ChangedScopeArgs,
    #[command(flatten)]
    pub extension_override: ExtensionOverrideArgs,
    #[command(flatten)]
    pub settings: super::utils::args::SettingArgs,
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub ai_timeout_seconds: u64,
    /// Task the candidate is judged against, carried in the request rubric.
    #[arg(long, value_name = "TEXT")]
    pub task: Option<String>,
    /// Resolve the component and its one reviewer, then exit without
    /// reviewing. Cook runs this at its placement before any work so a
    /// reviewer that cannot run there is refused at admission.
    #[arg(long)]
    pub preflight_only: bool,
}

const REVIEW_CHANGED_ONLY_LAB_UNSUPPORTED_REASON: &str =
    "--changed-only reviews stay local because their scope is the uncommitted working-tree diff.";

impl ReviewArgs {
    /// Project parent-first and action-first options into one action-aware
    /// state before preflight, routing, and execution consume this command.
    pub(crate) fn project_effective_child_args(&mut self) -> homeboy::core::Result<()> {
        let Some(command) = self.command.take() else {
            return Ok(());
        };

        if self.run_id.is_some() {
            return Err(unsupported_nested_option("--run-id"));
        }
        if (self.report.is_some() && !matches!(command, ReviewCommand::Ai(_)))
            || !self.banner.is_empty()
            || self.ci_profile.is_some()
        {
            return Err(unsupported_nested_option(
                "--report, --banner, or --ci-profile",
            ));
        }

        self.command = Some(match command {
            ReviewCommand::Batch(mut child) => {
                if self.changed.is_scoped()
                    || self.ai
                    || self.baseline_args.baseline
                    || self.baseline_args.ratchet
                {
                    return Err(unsupported_nested_option(
                        "batch uses its own target and does not support AI, markdown, or baseline writes",
                    ));
                }
                merge_component_args(&mut self.comp, &mut child.comp)?;
                merge_extension_ids(&mut self.extension_override, &mut child.extension_override);
                ReviewCommand::Batch(child)
            }
            ReviewCommand::Ai(mut child) => {
                merge_component_args(&mut self.comp, &mut child.comp)?;
                merge_changed_scope(&mut self.changed, &mut child.changed)?;
                merge_extension_ids(&mut self.extension_override, &mut child.extension_override);
                if self.changed.changed_only {
                    return Err(unsupported_nested_option(
                        "--changed-only for committed AI review",
                    ));
                }
                if self.ai_timeout_seconds != 600 {
                    child.ai_timeout_seconds = self.ai_timeout_seconds;
                }
                ReviewCommand::Ai(child)
            }
            ReviewCommand::Lint(mut args) => {
                merge_changed_scope(&mut self.changed, &mut args.changed)?;
                reject_conflicting_changed_scopes(&self.changed)?;
                merge_component_args(&mut self.comp, &mut args.comp)?;
                merge_extension_ids(&mut self.extension_override, &mut args.extension_override);
                merge_baseline_args(&mut self.baseline_args, &mut args.baseline_args);
                self.summary = merge_flag(self.summary, args.summary);
                args.summary = self.summary;
                ReviewCommand::Lint(args)
            }
            ReviewCommand::Test(mut args) => {
                if self.changed.changed_only {
                    return Err(unsupported_nested_option("--changed-only"));
                }
                merge_changed_since(&mut self.changed, &mut args.changed.since)?;
                merge_component_args(&mut self.comp, &mut args.comp)?;
                merge_extension_ids(&mut self.extension_override, &mut args.extension_override);
                merge_baseline_args(&mut self.baseline_args, &mut args.baseline_args);
                self.summary = merge_flag(self.summary, args.json_summary);
                args.json_summary = self.summary;
                ReviewCommand::Test(args)
            }
            ReviewCommand::Build(mut args) => {
                if self.changed.changed_only
                    || self.summary
                    || self.baseline_args.baseline
                    || self.baseline_args.ignore_baseline
                    || self.baseline_args.ratchet
                {
                    return Err(unsupported_nested_option(
                        "--changed-only, --summary, or baseline options",
                    ));
                }
                merge_extension_ids(&mut self.extension_override, &mut args.extension_override);
                args.target_id = merge_option(
                    "component",
                    self.comp.component.take(),
                    args.target_id.take(),
                )?;
                self.comp.component = args.target_id.clone();
                let path = merge_option("--path", self.comp.path.take(), args.scope.path.take())?;
                self.comp.path = path.clone();
                args.scope.path = path;
                merge_changed_since(&mut self.changed, &mut args.changed)?;
                ReviewCommand::Build(args)
            }
            ReviewCommand::Ci(args) => {
                if self.comp.component.is_some()
                    || self.comp.path.is_some()
                    || !self.extension_override.extensions.is_empty()
                    || self.changed.is_scoped()
                    || self.summary
                    || self.baseline_args.baseline
                    || self.baseline_args.ignore_baseline
                    || self.baseline_args.ratchet
                {
                    return Err(unsupported_nested_option("review scope or quality options"));
                }
                ReviewCommand::Ci(args)
            }
        });
        Ok(())
    }

    pub(crate) fn nested_component_args(&self) -> Option<&PositionalComponentArgs> {
        match self.command.as_ref()? {
            ReviewCommand::Ai(args) => Some(&args.comp),
            ReviewCommand::Batch(args) => Some(&args.comp),
            ReviewCommand::Lint(args) => Some(&args.comp),
            ReviewCommand::Test(args) => Some(&args.comp),
            ReviewCommand::Build(_) | ReviewCommand::Ci(_) => None,
        }
    }

    pub(crate) fn effective_extension_override_ids(&self) -> &[String] {
        match self.command.as_ref() {
            Some(ReviewCommand::Ai(args)) => &args.extension_override.extensions,
            Some(ReviewCommand::Batch(args)) => &args.extension_override.extensions,
            Some(ReviewCommand::Lint(args)) => &args.extension_override.extensions,
            Some(ReviewCommand::Test(args)) => &args.extension_override.extensions,
            Some(ReviewCommand::Build(args)) => &args.extension_override.extensions,
            _ => &self.extension_override.extensions,
        }
    }

    pub(crate) fn lab_changed_scope_component_args(&self) -> Option<&PositionalComponentArgs> {
        match self.command.as_ref() {
            Some(ReviewCommand::Lint(args))
                if args.changed.changed_only && args.changed.changed_since().is_none() =>
            {
                Some(&args.comp)
            }
            None if self.changed.changed_only && self.changed.changed_since().is_none() => {
                Some(&self.comp)
            }
            _ => None,
        }
    }

    pub(crate) fn lab_contract(&self) -> Option<LabCommandContract> {
        if self.ai {
            return Some(LabCommandContract::local_only(
                "review",
                "the AI review provider and authentication are installed on the invoking host",
            ));
        }
        if self.changed.changed_only {
            return Some(LabCommandContract::local_only(
                self.command
                    .as_ref()
                    .map_or(REVIEW_LAB_LABEL, ReviewCommand::lab_label),
                REVIEW_CHANGED_ONLY_LAB_UNSUPPORTED_REASON,
            ));
        }
        if let Some(command) = &self.command {
            return match command {
                ReviewCommand::Ai(_) => Some(LabCommandContract::local_only(
                    "review ai", "AI reviewers use operator-installed packages and authentication on this host; invoke on the runner after installing its private provider")),
                ReviewCommand::Lint(args) => args.lab_contract().map(|contract| {
                    local_first_for_small_changed_scope(
                        contract.with_hot_label("review lint"),
                        &args.comp,
                        &args.changed.lab.since,
                    )
                }),
                ReviewCommand::Test(args) => Some(local_first_for_small_changed_scope(
                    args.lab_contract().with_hot_label("review test"),
                    &args.comp,
                    &args.changed.since,
                )),
                ReviewCommand::Batch(args) => Some(args.lab_contract()),
                ReviewCommand::Build(_) | ReviewCommand::Ci(_) => Some(LabCommandContract::local_only(
                    command.lab_label(),
                    "this nested review subcommand has no portable Lab contract",
                )),
            };
        }
        if self.baseline_args.ratchet {
            Some(LabCommandContract::local_only(
                REVIEW_LAB_LABEL,
                "review ratchets write source-owned baseline state on the controller",
            ))
        } else {
            Some(LabCommandContract::portable(REVIEW_LAB_LABEL, None, true, &[]).release_gate())
        }
    }

    pub(crate) fn effective_component_args(&self) -> &PositionalComponentArgs {
        self.nested_component_args().unwrap_or(&self.comp)
    }
}

/// Largest `--changed-since` diff (in changed files) that `review lint` /
/// `review test` answer on the controller under `--placement auto`. A quick
/// local check on a small diff finishes faster than a Lab round-trip;
/// `--placement lab` still offloads explicitly.
pub(crate) const LOCAL_FIRST_CHANGED_FILES_MAX: usize = 25;

/// Keep a portable `review lint`/`review test` contract on the controller by
/// default when its `--changed-since` scope is small. This is the single owner
/// of the local-first decision: preflight placement, runner selection, and the
/// offload executor all read the resulting contract.
fn local_first_for_small_changed_scope(
    mut contract: LabCommandContract,
    comp: &PositionalComponentArgs,
    since: &ChangedSinceArgs,
) -> LabCommandContract {
    if !contract.is_portable() || !contract.routing_policy.default_lab_offload {
        return contract;
    }
    let Some(git_ref) = since.changed_since() else {
        return contract;
    };
    if changed_since_file_count(comp, git_ref)
        .is_some_and(|count| count <= LOCAL_FIRST_CHANGED_FILES_MAX)
    {
        contract.routing_policy.default_lab_offload = false;
        // A small diff is cheap: only a genuinely hot controller promotes it.
        contract.routing_policy.offload_only_when_hot = true;
    }
    contract
}

/// Changed-file count for a `--changed-since` scope, memoized per process
/// because every placement consumer re-reads the review Lab contract. `None`
/// when the target or ref cannot be resolved, which keeps the default Lab
/// routing.
fn changed_since_file_count(comp: &PositionalComponentArgs, git_ref: &str) -> Option<usize> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type Key = (Option<String>, Option<String>, String);
    static COUNTS: OnceLock<Mutex<HashMap<Key, Option<usize>>>> = OnceLock::new();
    let key = (
        comp.component.clone(),
        comp.path.clone(),
        git_ref.to_string(),
    );
    let counts = COUNTS.get_or_init(Default::default);
    if let Some(count) = counts.lock().ok()?.get(&key) {
        return *count;
    }
    let count = homeboy::core::component::resolve_target(
        homeboy::core::component::TargetSpec::new(comp.component.as_deref(), comp.path.as_deref()),
    )
    .ok()
    .and_then(|target| git::get_changes_since(&target.source_path.to_string_lossy(), git_ref).ok())
    .map(|changes| changes.files().len());
    counts.lock().ok()?.insert(key, count);
    count
}

fn unsupported_nested_option(option: &str) -> homeboy::core::Error {
    homeboy::core::Error::validation_invalid_argument(
        "review option",
        format!("{option} is not supported by this review action"),
        None,
        None,
    )
}

/// True when the caller asked for a markdown PR-comment section instead of
/// the structured JSON envelope. Used by the top-level dispatcher to route
/// the response through `RawOutputMode::Markdown`.
pub(crate) fn is_markdown_mode(args: &ReviewArgs) -> bool {
    (args.command.is_none() || matches!(args.command, Some(ReviewCommand::Ai(_))))
        && args.report.as_deref() == Some("pr-comment")
}

struct ReviewStageDescriptor<Args, Output: Serialize + ReviewArtifactFindings> {
    name: &'static str,
    include_changed_only_scope: bool,
    build_args: fn(&ReviewArgs, &ReviewExecutionContext) -> Args,
    run: fn(Args) -> CmdResult<Output>,
    finding_count: fn(&Output) -> usize,
}

enum ReviewStageRun {
    Lint(Box<ReviewStage<LintCommandOutput>>),
    Test(Box<ReviewStage<TestCommandOutput>>),
}

struct ReviewExecutionContext {
    scope: String,
    changed_file_count: Option<usize>,
    precomputed_changed_files: Option<git::ChangeSet>,
}

impl ReviewExecutionContext {
    /// The changed files whose new content the release guards can inspect.
    fn lintable_changed_files(&self) -> Option<Vec<String>> {
        self.precomputed_changed_files
            .as_ref()
            .map(git::ChangeSet::lintable_paths)
    }
}

impl<Args, Output: Serialize + ReviewArtifactFindings> ReviewStageDescriptor<Args, Output> {
    fn execute(
        &self,
        review_args: &ReviewArgs,
        component_label: &str,
        review_context: &ReviewExecutionContext,
    ) -> CmdResult<ReviewStage<Output>> {
        let (output, exit_code) = (self.run)((self.build_args)(review_args, review_context))?;
        let finding_count = (self.finding_count)(&output);

        let hint = format!(
            "Deep dive: homeboy review {} {}{}",
            self.name,
            component_label,
            scope_flag_suffix(review_args, self.include_changed_only_scope),
        );

        Ok((
            ReviewStage {
                stage: self.name.to_string(),
                ran: true,
                passed: exit_code == 0,
                exit_code,
                finding_count,
                hint,
                skipped_reason: None,
                output: Some(output),
            },
            exit_code,
        ))
    }
}

fn dispatch_review_plan_step(
    step: &PlanStep,
    args: &ReviewArgs,
    component_label: &str,
    review_context: &ReviewExecutionContext,
) -> homeboy::core::Result<Option<ReviewStageRun>> {
    match step.kind.as_str() {
        "review.lint" => {
            let descriptor = ReviewStageDescriptor {
                name: "lint",
                include_changed_only_scope: true,
                build_args: build_lint_args,
                run: lint::run,
                finding_count: lint_finding_count,
            };
            let (stage, _) = descriptor.execute(args, component_label, review_context)?;
            Ok(Some(ReviewStageRun::Lint(Box::new(stage))))
        }
        "review.test" => {
            let descriptor = ReviewStageDescriptor {
                name: "test",
                include_changed_only_scope: false,
                build_args: build_test_args,
                run: test::run,
                finding_count: test_finding_count,
            };
            let (stage, _) = descriptor.execute(args, component_label, review_context)?;
            Ok(Some(ReviewStageRun::Test(Box::new(stage))))
        }
        other => Err(homeboy::core::Error::internal_unexpected(format!(
            "review quality plan contains unsupported executable step '{other}'"
        ))),
    }
}

/// Inside a deterministic gate (Cook self-review), stream the review outcome
/// as the gate's artifact handoff: the gate keeps only a bounded stdout tail,
/// and the final JSON report carries raw provider streams.
fn hand_off_ai_outcome(result: &review::ai::AiReviewResult) {
    if std::env::var("HOMEBOY_GATE_ARTIFACT_HANDOFF").as_deref() != Ok("1") {
        return;
    }
    if let Ok(contents) = serde_json::to_string(&result.outcome()) {
        println!(
            "homeboy-gate-test-artifact {}",
            serde_json::json!({
                "reference": review::ai::GATE_ARTIFACT_REFERENCE,
                "contents": contents,
            })
        );
    }
}

pub fn run(mut args: ReviewArgs) -> CmdResult<Value> {
    match args.command.take() {
        Some(ReviewCommand::Ai(child)) => {
            let ctx = execution_context::resolve(&ResolveOptions {
                component_id: child.comp.component,
                path_override: child.comp.path,
                extension_overrides: child.extension_override.extensions,
                settings_overrides: child.settings.settings_overrides()?,
                settings_profile_json_overrides: child
                    .settings
                    .settings_profile_json_overrides()?,
                settings_json_overrides: child.settings.setting_json.clone(),
                ..Default::default()
            })?;
            if child.preflight_only {
                let provider = review::ai::preflight(&ctx)?;
                return Ok((
                    serde_json::json!({"command": "review ai", "preflight": {"component_id": ctx.component_id, "provider": provider}}),
                    0,
                ));
            }
            let base = child
                .changed
                .changed_since()
                .ok_or_else(|| unsupported_nested_option("AI review requires --changed-since"))?;
            args.ai = true;
            let review_observation =
                Some(observation::start(observation::ReviewObservationStart {
                    component_id: Some(&ctx.component_id),
                    component_label: Some(&ctx.component_id),
                    source_path: Some(&ctx.source_path),
                    args: &args,
                    scope: "changed-since",
                    changed_file_count: None,
                })?);
            observation::emit_early_lifecycle(&review_observation);
            let result = match review::ai::run(
                &ctx,
                base,
                child.task.as_deref(),
                Duration::from_secs(child.ai_timeout_seconds),
            ) {
                Ok(result) => result,
                Err(error) => {
                    observation::finish_error(review_observation, &error);
                    return Err(error);
                }
            };
            hand_off_ai_outcome(&result);
            let code = result.command_exit();
            let mut artifact = review::build_artifact(
                &ctx.component_id,
                &result.request.base_sha,
                &result.request.head_sha,
                vec![result.artifact_command()],
            );
            let metadata = review_observation.as_ref().map(|o| o.output_metadata());
            artifact.observation = metadata.clone();
            observation::finish_ai(review_observation, &result, &artifact);
            if args.report.as_deref() == Some("pr-comment") {
                Ok((
                    Value::String(review::render::render_ai_review(&result)),
                    code,
                ))
            } else {
                Ok((
                    serde_json::json!({"command": "review ai", "ai": result, "artifact": artifact, "observation": metadata,
                        "failure": if code != 0 { Some(serde_json::json!({"summary":result.reason.as_deref().unwrap_or("AI review did not complete")})) } else { None }}),
                    code,
                ))
            }
        }
        Some(ReviewCommand::Lint(mut lint_args)) => {
            let deadline = ReviewPreflightDeadline::start();
            let requested_source = lint_args.release_readiness_source.clone();
            let (component, mut phases) = capture_spans(|| {
                PhaseTimer::current().time("resolve_review_scope", || -> homeboy_core::Result<_> {
                    let component = load_component_with_deadline(&lint_args.comp, deadline)?;
                    // CI can lint a merge checkout while selecting committed files from
                    // the PR head. Locally, the scope includes working-tree edits.
                    let diff_head = super::utils::args::gate_diff_head().or_else(|| {
                        std::env::var("HOMEBOY_LINT_DIFF_HEAD")
                            .ok()
                            .filter(|head| !head.is_empty())
                    });
                    lint_args.changed.lab.since.precomputed_changed_files =
                        guarded_review_lint_scope(&component, &lint_args, diff_head.as_deref())?;
                    Ok(component)
                })
            });
            let component = component?;
            let (prepared, dependencies) = capture_spans(|| {
                PhaseTimer::current().time("setup_dependencies", || {
                    prepare_local_review_dependencies(&component, &None, deadline, false)
                })
            });
            phases.spans.extend(dependencies.spans);
            let result = prepared
                .and_then(|()| lint::run_with_preflight(review_lint_args(lint_args), phases));
            to_value_with_readiness_provenance(
                result,
                &component,
                requested_source.as_deref(),
                "lint",
            )
            .map(host_only::with_placement)
        }
        Some(ReviewCommand::Test(test_args)) => {
            let deadline = ReviewPreflightDeadline::start_test();
            let requested_source = test_args.release_readiness_source.clone();
            let (component, mut phases) = capture_spans(|| {
                PhaseTimer::current().time("resolve_review_scope", || {
                    load_component_with_deadline(&test_args.comp, deadline)
                })
            });
            let component = component?;
            let comparison = host_only::Comparison::prepare(&test_args, &component);
            let exact_comparison = test_args.review_exact_test_ids.is_some();
            let (prepared, dependencies) = capture_spans(|| {
                PhaseTimer::current().time("setup_dependencies", || {
                    prepare_local_review_dependencies(
                        &component,
                        &None,
                        deadline,
                        test_args.comp.path.is_some(),
                    )
                })
            });
            phases.spans.extend(dependencies.spans);
            let result = prepared.and_then(|()| test::run_with_preflight(test_args, phases));
            let (mut value, mut code) = to_value_with_readiness_provenance(
                result,
                &component,
                requested_source.as_deref(),
                "test",
            )
            .map(host_only::with_placement)?;
            if code == 124 {
                if let Some(summary) = value.pointer("/failure/summary").and_then(Value::as_str) {
                    use homeboy_engine_primitives::test_execution::REVIEW_TEST_TIMEOUT_PREFIX;
                    eprintln!("{REVIEW_TEST_TIMEOUT_PREFIX}{summary}");
                }
            }
            if exact_comparison {
                host_only::attach_comparison_identity(&mut value, &component.local_path);
            } else if let Some(comparison) = comparison.filter(|_| code != 0) {
                comparison.diagnose(&mut value, &mut code);
            }
            Ok((value, code))
        }
        Some(ReviewCommand::Batch(child)) => to_value(batch::run(child, args)),
        Some(ReviewCommand::Build(build_args)) => to_value(build::run(build_args)),
        Some(ReviewCommand::Ci(args)) => to_value(ci::run(args)),
        None => to_value(run_umbrella(args)),
    }
}

fn merge_option(
    option: &str,
    parent: Option<String>,
    child: Option<String>,
) -> homeboy::core::Result<Option<String>> {
    match (parent, child) {
        (Some(parent), Some(child)) if parent != child => {
            Err(homeboy::core::Error::validation_invalid_argument(
                "review option",
                format!("conflicting {option} values before and after the review action"),
                None,
                None,
            ))
        }
        (Some(value), _) | (_, Some(value)) => Ok(Some(value)),
        (None, None) => Ok(None),
    }
}

fn merge_component_args(
    parent: &mut PositionalComponentArgs,
    child: &mut PositionalComponentArgs,
) -> homeboy::core::Result<()> {
    let component = merge_option("component", parent.component.take(), child.component.take())?;
    let path = merge_option("--path", parent.path.take(), child.path.take())?;
    parent.component = component.clone();
    parent.path = path.clone();
    child.component = component;
    child.path = path;
    Ok(())
}

fn merge_changed_since(
    parent: &mut ChangedScopeArgs,
    child: &mut ChangedSinceArgs,
) -> homeboy::core::Result<()> {
    let changed_since = merge_option(
        "--changed-since",
        parent.lab.since.changed_since.take(),
        child.changed_since.take(),
    )?;
    parent.lab.since.changed_since = changed_since.clone();
    child.changed_since = changed_since;
    Ok(())
}

fn merge_changed_scope(
    parent: &mut ChangedScopeArgs,
    child: &mut ChangedScopeArgs,
) -> homeboy::core::Result<()> {
    merge_changed_since(parent, &mut child.lab.since)?;
    let changed_only = merge_flag(parent.changed_only, child.changed_only);
    parent.changed_only = changed_only;
    child.changed_only = changed_only;
    Ok(())
}

/// Clap only checks conflicts within one argument group. Review accepts scopes
/// on both sides of its action, so validate their canonical merge here.
fn reject_conflicting_changed_scopes(changed: &ChangedScopeArgs) -> homeboy::core::Result<()> {
    if changed.changed_only && changed.changed_since().is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "review option",
            "--changed-only conflicts with --changed-since",
            None,
            None,
        ));
    }
    Ok(())
}

fn merge_extension_ids(parent: &mut ExtensionOverrideArgs, child: &mut ExtensionOverrideArgs) {
    let mut effective = parent.extensions.clone();
    for extension in &child.extensions {
        if !effective.contains(extension) {
            effective.push(extension.clone());
        }
    }
    parent.extensions = effective.clone();
    child.extensions = effective;
}

fn merge_baseline_args(parent: &mut BaselineArgs, child: &mut BaselineArgs) {
    parent.baseline = merge_flag(parent.baseline, child.baseline);
    parent.ignore_baseline = merge_flag(parent.ignore_baseline, child.ignore_baseline);
    parent.ratchet = merge_flag(parent.ratchet, child.ratchet);
    *child = parent.clone();
}

fn merge_flag(parent: bool, child: bool) -> bool {
    parent || child
}

/// Portable release preflight consumes this child-produced provenance from the
/// command result. Capture it after execution on the runner that tested it.
fn to_value_with_readiness_provenance<T: Serialize>(
    result: CmdResult<T>,
    component: &homeboy::core::component::Component,
    requested_source: Option<&str>,
    gate: &str,
) -> CmdResult<Value> {
    let Some(requested_source) = requested_source else {
        return to_value(result);
    };
    let (mut value, exit_code) = match result {
        Ok(result) => to_value(Ok(result))?,
        Err(error) => (
            serde_json::json!({"failure": {
                "code": error.code.as_str(),
                "message": error.attributed_message(),
                "details": error.details,
                "retryable": error.retryable,
            }}),
            super::utils::response::exit_code_for_error(error.code),
        ),
    };
    let object = value.as_object_mut().ok_or_else(|| {
        homeboy::core::Error::internal_unexpected("review command output was not an object")
    })?;
    match collect_review_readiness(component, requested_source, gate) {
        Ok(readiness) => object.insert("release_readiness".to_string(), readiness),
        // Provenance collection must not replace the original gate failure.
        Err(error) if exit_code != 0 => object.insert(
            "release_readiness_error".to_string(),
            Value::String(error.attributed_message()),
        ),
        Err(error) => return Err(error),
    };
    Ok((value, exit_code))
}

fn collect_review_readiness(
    component: &homeboy::core::component::Component,
    requested_source: &str,
    gate: &str,
) -> homeboy::core::Result<Value> {
    let execution_provenance = crate::commands::utils::execution_provenance::captured();
    serde_json::to_value(ReviewChildReadinessEvidence {
        gate: gate.to_string(),
        requested_source_commit: requested_source.to_string(),
        source_commit: homeboy::core::git::get_head_commit(&component.local_path)?,
        runner_id: release_readiness_runner_id(
            execution_provenance.as_ref(),
            homeboy::core::resource_policy_context::lab_execution_runner_id(),
        ),
        provenance: homeboy_release::release::readiness_provenance(component)?,
    })
    .map_err(|error| {
        homeboy::core::Error::internal_unexpected(format!(
            "failed to serialize review readiness evidence: {error}"
        ))
    })
}

fn release_readiness_runner_id(
    execution_provenance: Option<&Value>,
    lab_execution_runner_id: Option<String>,
) -> Option<String> {
    execution_provenance
        .and_then(|value| {
            value
                .pointer("/resolved_execution/runner_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or(lab_execution_runner_id)
}

fn to_value<T: Serialize>(result: CmdResult<T>) -> CmdResult<Value> {
    let (output, exit_code) = result?;
    let value = serde_json::to_value(output).map_err(|error| {
        homeboy::core::Error::internal_unexpected(format!(
            "failed to serialize review command output: {error}"
        ))
    })?;
    Ok((value, exit_code))
}

fn review_lint_args(mut args: lint::LintArgs) -> lint::LintArgs {
    args.force_main_workflow = true;
    // `--summary` is the review-level compact output selector. Lint uses
    // `json_summary` to omit its full findings array from the response.
    args.json_summary |= args.summary;
    args
}

pub(crate) fn run_umbrella(args: ReviewArgs) -> CmdResult<ReviewCommandOutput> {
    if args.ai && (args.changed.changed_only || args.changed.changed_since().is_none()) {
        return Err(unsupported_nested_option(
            "--ai requires a committed --changed-since range",
        ));
    }
    if let Some(run_id) = args.run_id.as_deref() {
        return attach_to_persisted_review(run_id);
    }

    let deadline = ReviewPreflightDeadline::start();
    // Admit the durable review before resolving a component or probing scope.
    // A caller that disappears during either bounded preflight can therefore
    // still locate the exact run and its last persisted progress.
    let review_observation = Some(match std::env::var(DETACHED_REVIEW_RUN_ID_ENV) {
        Ok(run_id) => observation::resume_after_ownership_transfer(
            &run_id,
            DETACHED_OWNERSHIP_TRANSFER_DEADLINE,
        )?,
        Err(_) => observation::start(observation::ReviewObservationStart {
            component_id: args.comp.component.as_deref(),
            component_label: args.comp.component.as_deref(),
            source_path: None,
            args: &args,
            scope: "pending-discovery",
            changed_file_count: None,
        })?,
    });
    observation::emit_early_lifecycle(&review_observation);
    progress(
        &review_observation,
        "component_discovery",
        "component",
        "running",
    );

    // Resolve component ID (auto-discovers from CWD when omitted) and source
    // path so we can probe git for the changed-file set ourselves.
    let component_args = args.effective_component_args();
    let component = match load_component_with_deadline(&component_args, deadline) {
        Ok(component) => component,
        Err(error) => {
            observation::finish_error(review_observation, &error);
            return Err(error);
        }
    };
    let component_label = component.id.clone();
    let source_path = component.local_path.clone();
    let ai_candidate = if args.ai {
        match review::ai::candidate(
            Path::new(&source_path),
            args.changed.changed_since().expect("validated base"),
        ) {
            Ok(candidate) => Some(candidate),
            Err(error) => {
                observation::finish_error(review_observation, &error);
                return Err(error);
            }
        }
    } else {
        None
    };

    progress(
        &review_observation,
        "scope_discovery",
        "changed-files",
        "running",
    );
    let review_context = match preflight_review_scope(&args.changed, &source_path, deadline) {
        Ok(context) => context,
        Err(error) => {
            observation::finish_error(review_observation, &error);
            return Err(error);
        }
    };
    let scope = review_context.scope.clone();
    let changed_file_count = review_context.changed_file_count;

    let quality_plan = build_quality_plan(QualityPlanOptions::review(&component_label));

    if changed_file_count == Some(0) && !args.ai {
        let scope_label = if let Some(r) = args.changed.changed_since() {
            format!("since {}", r)
        } else {
            "in working tree".to_string()
        };
        let message = format!("No files changed {} — skipping review", scope_label);
        eprintln!("{}", message);

        let observation_metadata = review_observation.as_ref().map(|o| o.output_metadata());

        let mut output = ReviewService::skipped_output(
            ReviewOutputInput {
                component: component_label.clone(),
                plan: build_quality_plan(QualityPlanOptions::skipped_review(
                    &component_label,
                    "no files changed",
                )),
                observation: observation_metadata,
                scope: scope.clone(),
                changed_since: args.changed.changed_since().map(str::to_string),
                changed_file_count: Some(0),
                head_ref: review::git_ref(&source_path, "HEAD").unwrap_or_default(),
                hints: vec![message],
            },
            "no files changed",
            args.ci_profile.is_some(),
        );
        attach_review_actionable(&mut output);
        observation::finish_success(review_observation, &output, 0);
        return Ok((output, 0));
    }

    // The test phase restores its checkout, so establish the whole plan is
    // eligible before dependency hydration or any detector can begin.
    progress(
        &review_observation,
        "test_checkout_preflight",
        "clean-checkout",
        "running",
    );
    let checkout_path = source_path.clone();
    if let Err(error) = deadline.run("clean checkout validation", move || {
        homeboy_core::extension::test::ensure_clean_review_checkout(Path::new(&checkout_path))
    }) {
        observation::finish_error(review_observation, &error);
        return Err(error);
    }
    if let Err(error) =
        prepare_local_review_dependencies(&component, &review_observation, deadline, false)
    {
        observation::finish_error(review_observation, &error);
        return Err(error);
    }

    let mut top_hints: Vec<String> = Vec::new();

    // Changelog-edit guard (#4876): the configured target is release-owned.
    // Review has no release provenance, so a matching scoped mutation is an
    // authored edit and must fail rather than remain a non-blocking hint.
    let manual_changelog_edit = manual_changelog_edit(&component, &review_context);
    if let Some(violation) = &manual_changelog_edit {
        top_hints.push(violation.message.clone());
    }
    let manual_release_owned_mutations =
        manual_release_owned_mutations(&component, &source_path, &args, &review_context);
    for violation in &manual_release_owned_mutations {
        top_hints.push(violation.message.clone());
    }

    let mut lint_stage = None;
    let mut test_stage = None;
    let review_run_id = review_observation
        .as_ref()
        .map(|observation| observation.run_id().to_string());

    let stage_run = match review::execute_review_plan_steps(&quality_plan.steps, |step| {
        if review_run_id
            .as_deref()
            .is_some_and(observation::is_cancelled)
        {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "run-id",
                "review was cancelled before the next stage started",
                review_run_id.clone(),
                None,
            ));
        }
        progress(&review_observation, "test_execution", &step.kind, "running");
        let _heartbeat =
            StageHeartbeat::start(review_run_id.as_deref(), "test_execution", &step.kind);
        dispatch_review_plan_step(step, &args, &component_label, &review_context)
    }) {
        Ok(run) => run,
        Err(error) => {
            observation::finish_error(review_observation, &error);
            return Err(error);
        }
    };

    for stage_run in stage_run.results {
        match stage_run {
            ReviewStageRun::Lint(stage) => {
                lint_stage = Some(*stage);
            }
            ReviewStageRun::Test(stage) => {
                test_stage = Some(*stage);
            }
        }
    }

    let lint_stage = lint_stage.expect("review quality plan must include lint stage");
    let test_stage = test_stage.expect("review quality plan must include test stage");
    let ci_profile_stage = match (|| -> homeboy::core::Result<Option<ReviewStage<_>>> {
        let Some(profile) = args.ci_profile.as_ref() else {
            return Ok(None);
        };
        if review_run_id
            .as_deref()
            .is_some_and(observation::is_cancelled)
        {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "run-id",
                "review was cancelled before the CI stage started",
                review_run_id.clone(),
                None,
            ));
        }
        let ctx = execution_context::resolve(&ResolveOptions {
            component_id: args.comp.component.clone(),
            path_override: args.comp.path.clone(),
            capability: None,
            settings_overrides: Vec::new(),
            settings_profile_json_overrides: Vec::new(),
            settings_json_overrides: Vec::new(),
            extension_overrides: args.extension_override.extensions.clone(),
        })?;
        let extension_ids = ctx
            .component
            .extensions
            .as_ref()
            .map(|extensions| {
                let mut ids: Vec<String> = extensions.keys().cloned().collect();
                ids.sort();
                ids
            })
            .unwrap_or_default();
        let extension_id = ci_profile::select_extension_id(&extension_ids)?;
        let output = ci::run_local_selection(
            &ctx,
            &extension_id,
            CiRunSelection::Profile(profile.clone()),
        )?;
        let exit_code = output.exit_code;
        let finding_count = output.jobs.iter().filter(|job| !job.success).count();
        let stage = ReviewStage {
            stage: "ci".to_string(),
            ran: true,
            passed: exit_code == 0,
            exit_code,
            finding_count,
            hint: format!(
                "Deep dive: homeboy review ci run {} --profile {}",
                component_label, profile
            ),
            skipped_reason: None,
            output: Some(output),
        };
        Ok(Some(stage))
    })() {
        Ok(stage) => stage,
        Err(error) => {
            observation::finish_error(review_observation, &error);
            return Err(error);
        }
    };

    if args.changed.changed_only {
        top_hints.push("--changed-only scopes lint; test runs on the full component".to_string());
    }

    let observation_metadata = review_observation.as_ref().map(|o| o.output_metadata());
    let (mut output, overall_exit) = ReviewService::output_from_stages(
        ReviewOutputInput {
            component: component_label.clone(),
            plan: quality_plan,
            observation: observation_metadata,
            scope,
            changed_since: args.changed.changed_since().map(str::to_string),
            changed_file_count,
            head_ref: review::git_ref(&source_path, "HEAD").unwrap_or_default(),
            hints: top_hints,
        },
        ReviewStages {
            lint: lint_stage,
            test: test_stage,
            ci_profile: ci_profile_stage,
        },
    );
    let overall_exit = if args.ai {
        let reviewed = (|| {
            let ctx = execution_context::resolve(&ResolveOptions {
                component_id: args.comp.component.clone(),
                path_override: args.comp.path.clone(),
                extension_overrides: args.extension_override.extensions.clone(),
                ..Default::default()
            })?;
            let base = args
                .changed
                .changed_since()
                .ok_or_else(|| unsupported_nested_option("--ai requires --changed-since"))?;
            if ai_candidate.as_ref() != Some(&review::ai::candidate(&ctx.source_path, base)?) {
                let error = unsupported_nested_option(
                    "candidate changed during deterministic verification; rerun review",
                );
                return Err(error);
            }
            review::ai::run(
                &ctx,
                base,
                None,
                Duration::from_secs(args.ai_timeout_seconds),
            )
        })();
        let result = match reviewed {
            Ok(result) => result,
            Err(error) => {
                observation::finish_error(review_observation, &error);
                return Err(error);
            }
        };
        overall_exit.max(result.attach(&mut output))
    } else {
        overall_exit
    };
    let overall_exit =
        if manual_changelog_edit.is_some() || !manual_release_owned_mutations.is_empty() {
            output.summary.passed = false;
            output.summary.status = "failed".to_string();
            overall_exit.max(1)
        } else {
            overall_exit
        };
    attach_review_actionable(&mut output);

    print_human_summary(&output);

    observation::finish_success(review_observation, &output, overall_exit);

    Ok((output, overall_exit))
}

/// Start changed-only summary review in an independent session. This narrow
/// form admits its durable run before component, dependency, or changed-scope
/// discovery can block. `wait` observes that worker's terminal exit status.
pub(crate) fn detach_changed_only_summary(
    args: &ReviewArgs,
    normalized_args: &[String],
    wait: bool,
) -> homeboy::core::Result<Option<i32>> {
    if !args.changed.changed_only || !args.summary || args.command.is_some() {
        return Ok(None);
    }
    let observation = Some(observation::start(observation::ReviewObservationStart {
        component_id: args.comp.component.as_deref(),
        component_label: args.comp.component.as_deref(),
        source_path: None,
        args,
        scope: "pending-discovery",
        changed_file_count: None,
    })?);
    let run_id = observation
        .as_ref()
        .expect("observation is present")
        .run_id()
        .to_string();
    observation::emit_early_lifecycle(&observation);
    observation
        .as_ref()
        .expect("observation is present")
        .progress("handoff", "detached-worker", "starting");
    let executable = std::env::current_exe().map_err(|error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some("resolve detached review executable".to_string()),
        )
    })?;
    let mut command = Command::new(executable);
    command
        .args(normalized_args.iter().skip(1))
        .env(DETACHED_REVIEW_RUN_ID_ENV, &run_id)
        .stdin(Stdio::null())
        .stdout(if wait {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stderr(if wait {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
    homeboy::core::process::detach_from_caller_session(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let error = homeboy::core::Error::internal_io(
                error.to_string(),
                Some("spawn detached review worker".to_string()),
            );
            observation::finish_error(observation, &error);
            return Err(error);
        }
    };
    if let Err(error) = observation
        .as_ref()
        .expect("observation is present")
        .transfer_owner_to(child.id())
    {
        let _ = homeboy_engine_primitives::command::terminate_process_tree_and_reap(&mut child);
        observation::finish_error(observation, &error);
        return Err(error);
    }
    let launcher_observation = observation.as_ref().expect("observation is present");
    let handoff_started = Instant::now();
    while !launcher_observation.handoff_accepted(child.id())? {
        if handoff_started.elapsed() >= DETACHED_OWNERSHIP_TRANSFER_DEADLINE {
            let reason = format!(
                "detached review worker {} did not acknowledge ownership within {:?}",
                child.id(),
                DETACHED_OWNERSHIP_TRANSFER_DEADLINE
            );
            launcher_observation.fail_handoff(child.id(), &reason);
            let _ = homeboy_engine_primitives::command::terminate_process_tree_and_reap(&mut child);
            return Err(homeboy::core::Error::internal_unexpected(reason));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    launcher_observation.progress("handoff", "detached-worker", "accepted");
    if wait {
        return child
            .wait()
            .map(|status| Some(status.code().unwrap_or(1)))
            .map_err(|error| {
                homeboy::core::Error::internal_io(
                    error.to_string(),
                    Some("wait for durable review".to_string()),
                )
            });
    }
    let mut handoff = serde_json::json!({
        "schema": "homeboy/review-local-handoff/v1",
        "run_id": run_id,
        "status": "running",
    });
    add_handoff_commands(&mut handoff, normalized_args, Some(&run_id));
    println!("{handoff}");
    Ok(Some(0))
}

/// Add copyable controller-side commands to a review handoff. Watching or
/// reading logs inspects the existing run; retrying with `--wait` starts work.
pub(crate) fn add_handoff_commands(
    handoff: &mut serde_json::Value,
    argv: &[String],
    run_id: Option<&str>,
) {
    let mut wait_argv = argv.to_vec();
    let owned_len = crate::command_capability::homeboy_owned_args(argv).len();
    if let Some(index) = wait_argv[..owned_len]
        .iter()
        .position(|arg| arg == "--no-wait")
    {
        wait_argv.remove(index);
    }
    wait_argv.splice(..1, ["homeboy".to_string(), "--wait".to_string()]);
    let wait_argv = super::utils::execution_provenance::redact_execution_argv(&wait_argv);
    handoff["wait_command"] = homeboy_engine_primitives::shell::quote_args(&wait_argv).into();
    if let Some(run_id) = run_id {
        let run_id = homeboy_engine_primitives::shell::shell_arg(run_id);
        handoff["watch_command"] = format!("homeboy runs watch {run_id}").into();
        handoff["logs_command"] = format!("homeboy runs logs {run_id}").into();
    }
}

fn prepare_local_review_dependencies(
    component: &homeboy::core::component::Component,
    observation: &Option<observation::ReviewObservation>,
    deadline: ReviewPreflightDeadline,
    restrict_to_target: bool,
) -> homeboy::core::Result<()> {
    if crate::commands::skip_deps_hydration() {
        progress(observation, "dependency_setup", "dependencies", "skipped");
        return Ok(());
    }
    let policy = homeboy::core::deps::DependencyHydrationPolicy {
        timeout: deadline.remaining("dependency hydration")?,
        restrict_to_target,
        ..Default::default()
    };
    let deadline_ms = policy.timeout.as_millis();
    emit_local_review_setup_progress(LocalReviewSetupProgress {
        phase: "dependency_setup",
        status: "running",
        component: &component.id,
        provider: None,
        current: None,
        last_progress_ms_ago: None,
        deadline_ms,
        liveness: None,
    });
    progress(observation, "dependency_setup", "dependencies", "running");

    let component_id = component.id.clone();
    let run_id = observation
        .as_ref()
        .map(|observation| observation.run_id().to_string());
    let cancellation_run_id = run_id.clone();
    let dependency_progress = Arc::new(
        move |progress: &homeboy::core::deps::DependencyHydrationProgress| {
            emit_local_review_setup_progress(LocalReviewSetupProgress {
                phase: &progress.phase,
                status: "heartbeat",
                component: &component_id,
                provider: Some(&progress.provider_id),
                current: progress.current.as_deref(),
                last_progress_ms_ago: progress.last_progress_ms_ago,
                deadline_ms,
                liveness: None,
            });
            if let Some(run_id) = run_id.as_deref() {
                update_progress(
                    run_id,
                    &progress.phase,
                    progress.current.as_deref().unwrap_or(&progress.provider_id),
                    "heartbeat",
                );
            }
        },
    );
    let policy = homeboy::core::deps::DependencyHydrationPolicy {
        on_progress: dependency_progress,
        is_cancelled: Arc::new(move || {
            review_dependency_hydration_is_cancelled(cancellation_run_id.as_deref())
        }),
        ..policy
    };
    let outcomes = homeboy::core::deps::hydrate_declared_dependencies(
        Path::new(&component.local_path),
        "local_review",
        ".",
        &policy,
    )?;

    if let Some(failed) = outcomes
        .iter()
        .find(|outcome| outcome.status == homeboy::core::deps::DependencyHydrationStatus::Failed)
    {
        emit_local_review_setup_progress(LocalReviewSetupProgress {
            phase: "dependency_setup",
            status: "failed",
            component: &component.id,
            provider: Some(&failed.provider_id),
            current: None,
            last_progress_ms_ago: None,
            deadline_ms,
            liveness: None,
        });
        progress(
            observation,
            "dependency_setup",
            &failed.provider_id,
            "failed",
        );
        return Err(homeboy::core::Error::dependency_step_failed(
            "dependency.setup",
            &component.id,
            failed.exit_code,
            vec![format!(
                "provider={} termination={:?} reason={}",
                failed.provider_id, failed.termination, failed.reason
            )],
            Vec::new(),
            Some(format!(
                "homeboy component setup {} --path {}",
                component.id, component.local_path
            )),
            serde_json::to_value(failed).ok(),
        ));
    }

    emit_local_review_setup_progress(LocalReviewSetupProgress {
        phase: "dependency_setup",
        status: "completed",
        component: &component.id,
        provider: None,
        current: None,
        last_progress_ms_ago: None,
        deadline_ms,
        liveness: Some(homeboy_engine_primitives::command::CommandLiveness::Output),
    });
    progress(observation, "dependency_setup", "dependencies", "completed");
    Ok(())
}

fn review_dependency_hydration_is_cancelled(run_id: Option<&str>) -> bool {
    run_id.is_some_and(observation::is_cancelled)
}

fn load_component_with_deadline(
    args: &PositionalComponentArgs,
    deadline: ReviewPreflightDeadline,
) -> homeboy::core::Result<homeboy::core::component::Component> {
    let args = args.clone();
    deadline.run("component discovery", move || args.load())
}

fn progress(
    observation: &Option<observation::ReviewObservation>,
    phase: &str,
    current: &str,
    status: &str,
) {
    if let Some(observation) = observation {
        observation.progress(phase, current, status);
    }
}

fn update_progress(run_id: &str, phase: &str, current: &str, status: &str) {
    let Ok(store) = ObservationStore::open_initialized() else {
        return;
    };
    let Ok(Some(run)) = store.get_run(run_id) else {
        return;
    };
    let metadata = homeboy::core::observation::merge_metadata(
        run.metadata_json,
        serde_json::json!({
            "observation_status": "running",
            "progress": {
                "phase": phase,
                "current": current,
                "status": status,
                "updated_at": chrono::Utc::now().to_rfc3339(),
            },
        }),
    );
    let _ = store.update_running_run_metadata(run_id, metadata);
}

/// Keep the durable run fresh while an extension-owned command is silent. The
/// metadata update is the canonical heartbeat; stderr is never its only sink.
struct StageHeartbeat {
    stop: Arc<AtomicBool>,
    wake: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl StageHeartbeat {
    fn start(run_id: Option<&str>, phase: &str, current: &str) -> Option<Self> {
        let run_id = run_id?.to_string();
        let phase = phase.to_string();
        let current = current.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (wake, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                if receiver.recv_timeout(Duration::from_secs(5)).is_ok() {
                    break;
                }
                if !worker_stop.load(Ordering::Relaxed) {
                    update_progress(&run_id, &phase, &current, "heartbeat");
                }
            }
        });
        Some(Self {
            stop,
            wake,
            worker: Some(worker),
        })
    }
}

impl Drop for StageHeartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct LocalReviewSetupProgress<'a> {
    phase: &'a str,
    status: &'a str,
    component: &'a str,
    provider: Option<&'a str>,
    current: Option<&'a str>,
    last_progress_ms_ago: Option<u128>,
    deadline_ms: u128,
    /// Set on completed setup: the extension stage that follows emits no
    /// markers, so liveness goes back to its output (#16152).
    liveness: Option<homeboy_engine_primitives::command::CommandLiveness>,
}

fn emit_local_review_setup_progress(progress: LocalReviewSetupProgress<'_>) {
    eprintln!("{}", format_local_review_setup_progress(&progress));
    eprintln!(
        "HOMEBOY_PROGRESS {}",
        serde_json::json!({
            "phase": progress.phase,
            "current": progress.current.or(progress.provider).unwrap_or(progress.component),
            "status": progress.status,
            "component": progress.component,
            "provider": progress.provider,
            "last_progress_ms_ago": progress.last_progress_ms_ago,
            "deadline_ms": progress.deadline_ms,
            "liveness": progress.liveness,
        })
    );
}

fn format_local_review_setup_progress(progress: &LocalReviewSetupProgress<'_>) -> String {
    let provider = progress
        .provider
        .map(|provider| format!(" provider={provider}"))
        .unwrap_or_default();
    let current = progress
        .current
        .map(|current| format!(" current={current}"))
        .unwrap_or_default();
    let last_progress = progress
        .last_progress_ms_ago
        .map(|elapsed| format!(" last_progress={elapsed}ms"))
        .unwrap_or_default();
    format!(
        "[review] phase={} status={} component={}{}{}{} deadline={}ms",
        progress.phase,
        progress.status,
        progress.component,
        provider,
        current,
        last_progress,
        progress.deadline_ms,
    )
}

/// Return the persisted record rather than silently starting another expensive
/// review when an interrupted foreground client retries by ID.
fn attach_to_persisted_review(run_id: &str) -> CmdResult<ReviewCommandOutput> {
    let store = ObservationStore::open_initialized()?;
    let run = store.get_run(run_id)?.ok_or_else(|| {
        homeboy::core::Error::validation_invalid_argument(
            "run-id",
            "review run was not found",
            Some(run_id.to_string()),
            Some(vec![format!(
                "Run `homeboy runs show {run_id}` to inspect persisted runs."
            )]),
        )
    })?;
    if run.kind != "review" {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "run-id",
            "run-id must identify a review run",
            Some(run_id.to_string()),
            None,
        ));
    }

    let component = run
        .component_id
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let observation = homeboy::core::ObservationOutputMetadata::for_run("review", run_id);
    let mut output = ReviewService::skipped_output(
        ReviewOutputInput {
            component: component.clone(),
            plan: build_quality_plan(QualityPlanOptions::review(&component)),
            observation: Some(observation),
            scope: run.metadata_json.get("scope").and_then(Value::as_str).unwrap_or("full").to_string(),
            changed_since: run.metadata_json.get("changed_since").and_then(Value::as_str).map(str::to_string),
            changed_file_count: run.metadata_json.get("changed_file_count").and_then(Value::as_u64).and_then(|count| usize::try_from(count).ok()),
            head_ref: run.git_sha.unwrap_or_default(),
            hints: vec![format!(
                "Attached to persisted review run {run_id} (status {}); no new review was started. Watch it with: homeboy runs watch {run_id}",
                run.status
            )],
        },
        "attached to persisted run",
        false,
    );
    attach_review_actionable(&mut output);
    Ok((output, 0))
}

fn manual_changelog_edit(
    component: &homeboy::core::component::Component,
    review_context: &ReviewExecutionContext,
) -> Option<changelog::ChangelogGuardViolation> {
    let changed_files = review_context.lintable_changed_files()?;
    changelog::detect_manual_changelog_edit(
        component.changelog_target.as_deref(),
        &changed_files,
        component.release.allow_manual_changelog_edits,
        None,
    )
}

fn guarded_review_lint_scope(
    component: &homeboy::core::component::Component,
    args: &lint::LintArgs,
    diff_head: Option<&str>,
) -> homeboy::core::Result<Option<git::ChangeSet>> {
    let Some(changes) = resolve_review_scope(&args.changed, &component.local_path, diff_head)?
    else {
        return Ok(None);
    };
    let changed_files = changes.lintable_paths();
    if let Some(violation) = changelog::detect_manual_changelog_edit(
        component.changelog_target.as_deref(),
        &changed_files,
        component.release.allow_manual_changelog_edits,
        None,
    ) {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "changed-files",
            violation.message,
            Some(violation.path),
            None,
        ));
    }
    let violations = release_owned_mutations_for_scope(
        component,
        &component.local_path,
        &args.changed,
        &changed_files,
        diff_head,
    );
    if !violations.is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "changed-files",
            violations
                .iter()
                .map(|v| v.message.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            None,
            None,
        ));
    }
    Ok(Some(changes))
}

fn manual_release_owned_mutations(
    component: &homeboy::core::component::Component,
    source_path: &str,
    args: &ReviewArgs,
    review_context: &ReviewExecutionContext,
) -> Vec<version::ReleaseOwnedMutationViolation> {
    let Some(changed_files) = review_context.lintable_changed_files() else {
        return Vec::new();
    };
    release_owned_mutations_for_scope(
        component,
        source_path,
        &args.changed,
        &changed_files,
        Some("HEAD"),
    )
}

fn release_owned_mutations_for_scope(
    component: &homeboy::core::component::Component,
    source_path: &str,
    changed: &ChangedScopeArgs,
    changed_files: &[String],
    diff_head: Option<&str>,
) -> Vec<version::ReleaseOwnedMutationViolation> {
    let baseline = changed
        .changed_since()
        .or(changed.changed_only.then_some("HEAD"));
    let Some(baseline) = baseline else {
        return Vec::new();
    };

    let mutations = changed_files
        .iter()
        .filter_map(|file| {
            // Without a committed diff head, compare against the working tree.
            let read_worktree = changed.changed_only || diff_head.is_none();
            let head = diff_head.unwrap_or("HEAD");
            version_mutation_at(source_path, baseline, head, file, read_worktree)
        })
        .collect::<Vec<_>>();
    version::detect_manual_release_owned_mutations(component, &mutations, None)
}

fn version_mutation_at(
    source_path: &str,
    baseline: &str,
    head: &str,
    file: &str,
    dirty_worktree: bool,
) -> Option<version::VersionMutation> {
    let before = git_file_at(source_path, baseline, file)?;
    let after = if dirty_worktree {
        std::fs::read_to_string(Path::new(source_path).join(file)).ok()?
    } else {
        git_file_at(source_path, head, file)?
    };
    Some(version::VersionMutation {
        file: file.to_string(),
        before,
        after,
    })
}

fn git_file_at(source_path: &str, revision: &str, file: &str) -> Option<String> {
    let spec = format!("{revision}:{file}");
    let output =
        homeboy_core::git::run_git_output(source_path.as_ref(), &["show", &spec], "git").ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

fn attach_review_actionable(output: &mut ReviewCommandOutput) {
    if let Some(observation) = &output.observation {
        output.actionable = Some(actionable_metadata_value_for_run_ref(
            observation.run_id.clone(),
            "review",
            "homeboy-review",
        ));
    }
}

fn resolve_review_scope(
    changed: &ChangedScopeArgs,
    source_path: &str,
    diff_head: Option<&str>,
) -> homeboy::core::Result<Option<git::ChangeSet>> {
    if let Some(changes) = changed.resolve()? {
        return Ok(Some(changes));
    }
    match (changed.changed_since(), diff_head, changed.changed_only) {
        (Some(base), Some(head), _) => {
            git::get_committed_changes_between(source_path, base, head).map(Some)
        }
        (Some(base), None, _) => git::get_changes_since(source_path, base).map(Some),
        // Only lint scopes to the working tree, and it takes every dirty path.
        (None, _, true) => git::get_dirty_files(source_path)
            .map(|files| Some(git::ChangeSet::from_edited_paths(files))),
        _ => Ok(None),
    }
}

fn preflight_review_scope(
    changed: &ChangedScopeArgs,
    source_path: &str,
    deadline: ReviewPreflightDeadline,
) -> homeboy::core::Result<ReviewExecutionContext> {
    let changed = changed.clone();
    let source_path = source_path.to_string();
    deadline.run("changed-scope discovery", move || {
        let scope = if changed.changed_since().is_some() {
            "changed-since"
        } else if changed.changed_only {
            "changed-only"
        } else {
            "full"
        }
        .to_string();

        // Probe once at the umbrella level so review can short-circuit before
        // extension setup, include a stable changed-file count in its artifact,
        // and pass the same resolved scope to each internal stage.
        let diff_head = super::utils::args::gate_diff_head();
        let precomputed_changed_files =
            resolve_review_scope(&changed, &source_path, diff_head.as_deref())?;
        let changed_file_count = precomputed_changed_files
            .as_ref()
            .map(|changes| changes.files().len());

        Ok(ReviewExecutionContext {
            scope,
            changed_file_count,
            precomputed_changed_files,
        })
    })
}

/// Write the stable review artifact to `--output` for automated consumers.
/// Falls back to the generic JSON envelope if the review command failed before
/// producing an artifact.
pub(crate) fn write_artifact_to_file(
    result: &homeboy::core::Result<Value>,
    path: &str,
    _exit_code: i32,
) -> bool {
    let Ok(data) = result else {
        return false;
    };
    let Some(artifact) = data.get("artifact") else {
        return false;
    };

    let json = match serde_json::to_string_pretty(artifact) {
        Ok(j) => j,
        Err(e) => {
            eprintln!(
                "Warning: failed to serialize review artifact for --output: {}",
                e
            );
            return true;
        }
    };

    if let Err(e) = write_output_file_atomically(path, json, OutputWriteOptions::artifact()) {
        eprintln!("Warning: failed to write --output file '{}': {}", path, e);
    }
    true
}

fn scope_flag_suffix(args: &ReviewArgs, include_changed_only: bool) -> String {
    if let Some(r) = args.changed.changed_since() {
        format!(" --changed-since={}", r)
    } else if args.changed.changed_only && include_changed_only {
        " --changed-only".to_string()
    } else {
        String::new()
    }
}

fn build_lint_args(args: &ReviewArgs, review_context: &ReviewExecutionContext) -> lint::LintArgs {
    lint::LintArgs {
        no_wait: false,
        comp: args.effective_component_args().clone(),
        release_readiness_source: None,
        // Capture extension chatter for markdown without dropping lint findings.
        summary: args.summary || args.report.as_deref() == Some("pr-comment"),
        file: None,
        glob: None,
        changed: ChangedScopeArgs {
            lab: LabChangedScopeArgs {
                since: ChangedSinceArgs {
                    changed_since: args.changed.changed_since().map(str::to_string),
                    precomputed_changed_files: review_context.precomputed_changed_files.clone(),
                },
                lab_changed_files_json: None,
            },
            changed_only: args.changed.changed_only,
        },
        force_main_workflow: true,
        ci_job: None,
        sniff_filters: Default::default(),
        category: None,
        fix: false,
        recorded_findings: None,
        force: false,
        extension_override: args.extension_override.clone(),
        setting_args: Default::default(),
        baseline_args: args.baseline_args.clone(),
        json_summary: args.summary,
    }
}

fn build_test_args(args: &ReviewArgs, review_context: &ReviewExecutionContext) -> test::TestArgs {
    test::TestArgs {
        no_wait: false,
        comp: args.effective_component_args().clone(),
        release_readiness_source: None,
        review_exact_test_ids: None,
        extension_override: args.extension_override.clone(),
        skip_lint: true,
        coverage: false,
        coverage_min: None,
        baseline_args: args.baseline_args.clone(),
        analyze: false,
        changed: LabChangedScopeArgs {
            since: ChangedSinceArgs {
                changed_since: args.changed.changed_since().map(str::to_string),
                precomputed_changed_files: review_context.precomputed_changed_files.clone(),
            },
            lab_changed_files_json: None,
        },
        ci_job: None,
        differential: false,
        differential_base: "origin/main".to_string(),
        populate_differential_baseline: false,
        setting_args: Default::default(),
        args: Vec::new(),
        // The markdown renderer owns stdout; retain child output in run evidence.
        json_summary: args.summary || args.report.as_deref() == Some("pr-comment"),
        preflight_only: false,
        preview: false,
        restore_checkout: true,
    }
}

fn lint_finding_count(output: &LintCommandOutput) -> usize {
    output.findings.as_ref().map(|f| f.len()).unwrap_or(0)
        + output
            .formatting_findings
            .as_ref()
            .map(|formatting| formatting.files.len().max(1))
            .unwrap_or(0)
}

fn test_finding_count(output: &TestCommandOutput) -> usize {
    output
        .test_counts
        .as_ref()
        .map(|c| c.failed as usize)
        .unwrap_or(0)
}

/// Print a compact human-readable summary to stderr so users running
/// `homeboy review` interactively see a skim-friendly report on top of the
/// JSON envelope. Mirrors the per-command stderr status hints.
fn print_human_summary(output: &ReviewCommandOutput) {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() {
        return;
    }

    eprintln!();
    eprintln!(
        "[review] {}: {} (component {}, scope {})",
        if output.summary.passed {
            "PASS"
        } else {
            "FAIL"
        },
        output.summary.status,
        output.summary.component,
        output.summary.scope,
    );
    print_stage_line(&output.lint);
    print_stage_line(&output.test);
    if let Some(ref stage) = output.ci_profile {
        print_stage_line(stage);
    }
    for hint in &output.summary.hints {
        eprintln!("[review] hint: {}", hint);
    }
}

fn print_stage_line<T: Serialize>(stage: &ReviewStage<T>) {
    let marker = if !stage.ran {
        "skipped"
    } else if stage.passed {
        "passed"
    } else {
        "failed"
    };
    eprintln!(
        "[review]   {:<6} {:<7} findings={} exit={}",
        stage.stage, marker, stage.finding_count, stage.exit_code,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_surface::{Cli, Commands};
    use crate::commands::utils::args::{BaselineArgs, PositionalComponentArgs};
    use clap::Parser;
    use homeboy::core::observation::RunStatus;

    /// Minimal CLI wrapper to exercise clap parsing of `ReviewArgs`.
    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        review: ReviewArgs,
    }

    fn projected_review(argv: &[&str]) -> ReviewArgs {
        let cli = Cli::try_parse_from(argv)
            .unwrap_or_else(|error| panic!("review command should parse: {argv:?}\n{error}"));
        let Commands::Review(mut review) = cli.command else {
            panic!("expected review command");
        };
        review
            .project_effective_child_args()
            .expect("review child projection should succeed");
        review
    }

    #[test]
    fn review_lab_contracts_keep_host_owned_modes_local() {
        use homeboy_core::lab_contract::LabCommandPortability;

        for (flags, reason_fragment) in [
            (&["--changed-only"][..], "uncommitted working-tree diff"),
            (
                &["--changed-since=origin/main", "--ai"][..],
                "AI review provider",
            ),
            (
                &["--changed-since=origin/main", "--ratchet"][..],
                "baseline state",
            ),
        ] {
            let argv = ["homeboy", "review", "fixture"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect::<Vec<_>>();
            let contract = projected_review(&argv).lab_contract().unwrap();
            assert!(
                matches!(contract.portability, LabCommandPortability::LocalOnly(reason)
                if reason.contains(reason_fragment)),
                "{argv:?}: {contract:?}"
            );
        }
    }

    /// `review test <component>` offloaded to a Lab runner must declare the
    /// component's test secret env source so the runner resolves the declared
    /// names from its own `secret_env` refs (#15938).
    #[test]
    fn review_test_contract_declares_component_test_secret_env_source() {
        let review = projected_review(&[
            "homeboy",
            "review",
            "test",
            "homeboy",
            "--changed-since",
            "origin/main",
        ]);
        let contract = review.lab_contract().expect("review test lab contract");

        assert!(contract.is_portable());
        assert_eq!(contract.hot_label, "review test");
        assert_eq!(
            contract.secret_env_sources,
            &[homeboy_core::lab_contract::LabSecretEnvSource::ComponentTest]
        );
    }

    /// A quick `--changed-since` check on a small diff stays on the controller
    /// under `--placement auto`; a large diff keeps the default Lab offload.
    #[test]
    fn small_changed_since_scope_runs_review_lint_and_test_locally_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(root.as_ref())
                .try_execute(&args)
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(root.join("homeboy.json"), r#"{"id":"local-first-fixture"}"#).unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        let base = String::from_utf8(
            homeboy_test_support::git::GitFixture::new(root.as_ref())
                .try_execute(&["rev-parse", "HEAD"])
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let commit_files = |count: usize, prefix: &str| {
            for index in 0..count {
                std::fs::write(root.join(format!("{prefix}{index}.txt")), "x").unwrap();
            }
            git(&["add", "."]);
            git(&["commit", "-m", prefix]);
            String::from_utf8(
                homeboy_test_support::git::GitFixture::new(root.as_ref())
                    .try_execute(&["rev-parse", "HEAD"])
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_string()
        };
        // Since `large_head` only the two small files changed; since `base`
        // the diff also carries every large-scope file.
        let large_head = commit_files(LOCAL_FIRST_CHANGED_FILES_MAX + 1, "large");
        commit_files(2, "small");
        let path = root.to_str().unwrap();
        let contract = |action: &str, since: &str| {
            projected_review(&[
                "homeboy",
                "review",
                action,
                "--path",
                path,
                "--changed-since",
                since,
            ])
            .lab_contract()
            .expect("review lab contract")
        };

        for action in ["lint", "test"] {
            let small = contract(action, &large_head);
            assert!(small.is_portable(), "{action}");
            assert!(!small.routing_policy.default_lab_offload, "{action}");
            assert!(small.routing_policy.offload_only_when_hot, "{action}");

            let large = contract(action, &base);
            assert!(large.routing_policy.default_lab_offload, "{action}");
        }
    }

    #[test]
    fn review_action_projection_makes_parent_and_action_options_identical() {
        let lint_scoped_before = projected_review(&[
            "homeboy",
            "review",
            "--path",
            "fixture-path",
            "--extension",
            "fixture-extension",
            "--changed-since",
            "main",
            "--summary",
            "--baseline",
            "lint",
            "fixture",
        ]);
        let lint_scoped_after = projected_review(&[
            "homeboy",
            "review",
            "lint",
            "fixture",
            "--path",
            "fixture-path",
            "--extension",
            "fixture-extension",
            "--changed-since",
            "main",
            "--summary",
            "--baseline",
        ]);
        for review in [&lint_scoped_before, &lint_scoped_after] {
            let Some(ReviewCommand::Lint(args)) = review.command.as_ref() else {
                panic!("expected lint action");
            };
            assert_eq!(args.comp.path.as_deref(), Some("fixture-path"));
            assert_eq!(args.extension_override.extensions, ["fixture-extension"]);
            assert_eq!(args.changed.changed_since(), Some("main"));
            assert!(args.summary && args.baseline_args.baseline);
        }

        let lint_before = projected_review(&[
            "homeboy",
            "review",
            "--changed-only",
            "--summary",
            "lint",
            "fixture",
        ]);
        let lint_after = projected_review(&[
            "homeboy",
            "review",
            "lint",
            "fixture",
            "--changed-only",
            "--summary",
        ]);
        for review in [&lint_before, &lint_after] {
            let Some(ReviewCommand::Lint(args)) = review.command.as_ref() else {
                panic!("expected lint action");
            };
            assert!(args.changed.changed_only && args.summary);
        }

        let test_before = projected_review(&[
            "homeboy",
            "review",
            "--changed-since",
            "main",
            "--summary",
            "test",
            "fixture",
        ]);
        let test_after = projected_review(&[
            "homeboy",
            "review",
            "test",
            "fixture",
            "--changed-since",
            "main",
            "--json-summary",
        ]);
        for review in [&test_before, &test_after] {
            let Some(ReviewCommand::Test(args)) = review.command.as_ref() else {
                panic!("expected test action");
            };
            assert_eq!(args.changed.changed_since(), Some("main"));
            assert!(args.json_summary);
        }

        let build_before = projected_review(&[
            "homeboy",
            "review",
            "--changed-since",
            "main",
            "build",
            "fixture",
        ]);
        let build_after = projected_review(&[
            "homeboy",
            "review",
            "build",
            "fixture",
            "--changed-since",
            "main",
        ]);
        for review in [&build_before, &build_after] {
            let Some(ReviewCommand::Build(args)) = review.command.as_ref() else {
                panic!("expected build action");
            };
            assert_eq!(args.target_id.as_deref(), Some("fixture"));
            assert_eq!(args.changed.changed_since(), Some("main"));
        }
    }

    #[test]
    fn review_action_projection_routes_extension_override_to_build() {
        let review = projected_review(&[
            "homeboy",
            "review",
            "--extension",
            "fixture",
            "build",
            "fixture",
        ]);
        let Some(ReviewCommand::Build(args)) = review.command else {
            panic!("expected build action");
        };
        assert_eq!(args.extension_override.extensions, ["fixture"]);
    }

    #[test]
    fn review_action_projection_rejects_options_not_shared_by_the_action() {
        let mut cli = Cli::try_parse_from(["homeboy", "review", "--summary", "build", "fixture"])
            .expect("command parses before projection");
        let Commands::Review(review) = &mut cli.command else {
            panic!("expected review command");
        };
        let error = review
            .project_effective_child_args()
            .expect_err("unsupported child option must fail before routing");
        assert!(error.message.contains("not supported"), "{error}");

        assert!(
            Cli::try_parse_from(["homeboy", "review", "test", "fixture", "--changed-only"])
                .is_err()
        );
    }

    #[test]
    fn review_action_projection_normalizes_equal_duplicates_and_rejects_conflicts() {
        let review = projected_review(&[
            "homeboy",
            "review",
            "--path",
            "-fixture-path",
            "--changed-since",
            "-base",
            "--extension",
            "fixture-extension",
            "lint",
            "fixture",
            "--path",
            "-fixture-path",
            "--changed-since",
            "-base",
            "--extension",
            "fixture-extension",
        ]);
        let Some(ReviewCommand::Lint(args)) = review.command else {
            panic!("expected lint action");
        };
        assert_eq!(review.comp.path.as_deref(), Some("-fixture-path"));
        assert_eq!(args.changed.changed_since(), Some("-base"));
        assert_eq!(args.extension_override.extensions, ["fixture-extension"]);

        for argv in [
            [
                "homeboy",
                "review",
                "--path",
                "parent-path",
                "lint",
                "fixture",
                "--path",
                "child-path",
            ]
            .as_slice(),
            [
                "homeboy",
                "review",
                "--changed-since",
                "parent-base",
                "test",
                "fixture",
                "--changed-since",
                "child-base",
            ]
            .as_slice(),
        ] {
            let mut cli = Cli::try_parse_from(argv).expect("conflicting command should parse");
            let Commands::Review(review) = &mut cli.command else {
                panic!("expected review command");
            };
            let error = review
                .project_effective_child_args()
                .expect_err("conflicting cross-position options must fail");
            assert_eq!(
                error.code,
                homeboy::core::ErrorCode::ValidationInvalidArgument
            );
            assert!(error.message.contains("conflicting"), "{error}");
        }
    }

    #[test]
    fn review_action_projection_rejects_cross_position_changed_scopes() {
        for action in ["lint"] {
            for argv in [
                [
                    "homeboy",
                    "review",
                    "--changed-only",
                    action,
                    "fixture",
                    "--changed-since",
                    "main",
                ]
                .as_slice(),
                [
                    "homeboy",
                    "review",
                    "--changed-since",
                    "main",
                    action,
                    "fixture",
                    "--changed-only",
                ]
                .as_slice(),
            ] {
                let mut cli = Cli::try_parse_from(argv)
                    .unwrap_or_else(|error| panic!("command should parse: {argv:?}\n{error}"));
                let Commands::Review(review) = &mut cli.command else {
                    panic!("expected review command");
                };
                let error = review.project_effective_child_args().expect_err(&format!(
                    "cross-position changed scopes must conflict: {action} {argv:?}"
                ));
                assert!(error
                    .message
                    .contains("--changed-only conflicts with --changed-since"));
            }
        }
    }

    #[test]
    fn review_dependency_hydration_observes_durable_cancellation() {
        homeboy::test_support::with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run_with_id(
                    homeboy::core::observation::NewRunRecordBuilder::new("review")
                        .metadata(serde_json::json!({}))
                        .build(),
                    "cancelled-review-hydration".to_string(),
                )
                .expect("review run");
            assert!(!review_dependency_hydration_is_cancelled(Some(&run.id)));
            store
                .finish_running_run(&run.id, RunStatus::Skipped, None)
                .expect("cancel review");
            assert!(review_dependency_hydration_is_cancelled(Some(&run.id)));
        });
    }

    #[test]
    fn portable_review_gate_error_emits_typed_readiness_and_original_diagnostic() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let (_temp, repo) =
                homeboy::core::test_support::shared_committed_git_repo_fixture("portable-review");
            let component = homeboy::core::component::Component {
                id: "portable-review".to_string(),
                local_path: repo.display().to_string(),
                ..Default::default()
            };
            let source = homeboy::core::git::get_head_commit(&component.local_path).unwrap();
            let error = crate::commands::utils::response::attach_portable_review_error_run(
                homeboy::core::Error::internal_unexpected("test workflow could not start"),
                true,
                Some("portable-error-run"),
                "test",
            );
            let (data, code) = to_value_with_readiness_provenance::<Value>(
                Err(error),
                &component,
                Some(&source),
                "test",
            )
            .expect("structured gate failure");
            let envelope =
                crate::commands::utils::response::cli_response_for_json_result_for_identity(
                    &Ok(data),
                    code,
                    &crate::commands::utils::response::CommandIdentity::with_operation(
                        "review", "test",
                    ),
                    None,
                );
            let envelope = serde_json::to_value(envelope).unwrap();
            assert_eq!(envelope["success"], false);
            assert_eq!(envelope["summary"], "test workflow could not start");
            assert_eq!(envelope["run"]["id"], "portable-error-run");
            assert_eq!(
                envelope["data"]["release_readiness"]["source_commit"],
                source
            );
            assert_eq!(envelope["data"]["release_readiness"]["gate"], "test");
        });
    }

    #[test]
    fn release_readiness_runner_prefers_routed_provenance_then_durable_runner() {
        let routed = serde_json::json!({
            "resolved_execution": { "runner_id": "routed-runner" }
        });
        let local_child = serde_json::json!({
            "resolved_execution": { "location": "controller", "runner_id": null }
        });

        assert_eq!(
            release_readiness_runner_id(Some(&routed), Some("durable-runner".to_string()))
                .as_deref(),
            Some("routed-runner")
        );
        assert_eq!(
            release_readiness_runner_id(Some(&local_child), Some("homeboy-lab".to_string()))
                .as_deref(),
            Some("homeboy-lab")
        );
    }

    #[test]
    fn markdown_mode_requires_pr_comment_report_on_umbrella_review() {
        let markdown = |argv: &[&str]| {
            is_markdown_mode(&TestCli::try_parse_from(argv).expect("should parse").review)
        };
        assert!(markdown(&["test", "my-comp", "--report=pr-comment"]));
        assert!(!markdown(&["test", "my-comp"]));
    }

    #[test]
    fn parses_repeatable_pr_comment_banners_in_order() {
        let cli = TestCli::try_parse_from([
            "test",
            "my-comp",
            "--report=pr-comment",
            "--banner",
            "autofix=applied 3 file(s)",
            "--banner=binary-source=fallback",
            "--banner",
            "custom=value=with=equals",
        ])
        .expect("should parse repeatable banners");

        assert_eq!(
            cli.review.banner,
            vec![
                ("autofix".to_string(), "applied 3 file(s)".to_string()),
                ("binary-source".to_string(), "fallback".to_string()),
                ("custom".to_string(), "value=with=equals".to_string()),
            ]
        );
    }

    #[test]
    fn write_artifact_to_file_writes_direct_artifact_with_observation_pointer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ci-results").join("review.json");
        let result = Ok(serde_json::json!({
            "command": "review",
            "observation": {
                "schema": "homeboy/observation-pointer/v1",
                "run_id": "run-123",
                "kind": "review",
                "details": {
                    "query": "homeboy runs show run-123",
                    "artifacts": "homeboy runs artifacts run-123",
                    "export_bundle": "homeboy runs export --run run-123 --output ~/.local/share/homeboy/exports/run-123"
                }
            },
            "artifact": {
                "schema": "homeboy/review/v1",
                "component": "homeboy",
                "status": "passed",
                "generated_at": "2026-04-28T00:00:00Z",
                "base_ref": "origin/main",
                "head_ref": "abc123",
                "observation": {
                    "schema": "homeboy/observation-pointer/v1",
                    "run_id": "run-123",
                    "kind": "review",
                    "details": {
                        "query": "homeboy runs show run-123",
                        "artifacts": "homeboy runs artifacts run-123",
                        "export_bundle": "homeboy runs export --run run-123 --output ~/.local/share/homeboy/exports/run-123"
                    }
                },
                "commands": []
            }
        }));

        assert!(write_artifact_to_file(
            &result,
            path.to_str().expect("utf8 path"),
            0
        ));

        let written = std::fs::read_to_string(path).expect("artifact written");
        let json: serde_json::Value = serde_json::from_str(&written).expect("valid json");
        assert_eq!(json["schema"], "homeboy/review/v1");
        assert_eq!(json["observation"]["run_id"], "run-123");
        assert_eq!(
            json["observation"]["details"]["query"],
            "homeboy runs show run-123"
        );
        assert!(
            json.get("success").is_none(),
            "artifact remains the direct review artifact, not the CLI envelope"
        );
    }

    #[test]
    fn scope_flag_suffix_renders_scope_and_drops_changed_only_when_not_allowed() {
        let mut args = review_args_fixture();
        assert_eq!(scope_flag_suffix(&args, true), "");
        assert_eq!(scope_flag_suffix(&args, false), "");

        args.changed.changed_only = true;
        assert_eq!(scope_flag_suffix(&args, true), " --changed-only");
        // Test still runs full-component.
        assert_eq!(scope_flag_suffix(&args, false), "");

        args.changed.changed_only = false;
        args.changed.lab.since.changed_since = Some("trunk".to_string());
        assert_eq!(scope_flag_suffix(&args, true), " --changed-since=trunk");
        assert_eq!(scope_flag_suffix(&args, false), " --changed-since=trunk");
    }

    #[test]
    fn scoped_review_lint_args_do_not_use_self_check_dispatch() {
        let mut args = review_args_fixture();
        args.changed.lab.since.changed_since = Some("origin/main".to_string());
        let review_context = ReviewExecutionContext {
            scope: "changed-since".to_string(),
            changed_file_count: Some(1),
            precomputed_changed_files: Some(git::ChangeSet::from_edited_paths([
                "src/lib.rs".to_string()
            ])),
        };

        let lint_args = build_lint_args(&args, &review_context);

        assert_eq!(lint_args.changed.changed_since(), Some("origin/main"));
        assert_eq!(
            lint_args.changed.lab.since.precomputed_changed_files,
            review_context.precomputed_changed_files
        );
        assert!(
            !lint_args.should_use_self_check_dispatch(),
            "review-scoped lint must run the main lint workflow, not full self-check scripts"
        );
    }

    /// The umbrella review resolves one change set for both stages. Counting only
    /// lintable files would skip a change that only deletes or renames (#21195).
    #[test]
    fn review_scope_hands_deletions_to_the_test_stage() {
        use homeboy_test_support::git::run as git_run;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        git_run(root, &["init", "-q"]);
        git_run(root, &["config", "user.email", "test@example.com"]);
        git_run(root, &["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("check.sh"), "#!/bin/sh\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-qm", "base"]);
        git_run(root, &["rm", "-q", "check.sh"]);
        git_run(root, &["commit", "-qm", "delete script"]);
        let mut args = review_args_fixture();
        args.changed.lab.since.changed_since = Some("HEAD~1".to_string());

        let context =
            preflight_review_scope(&args.changed, root, ReviewPreflightDeadline::start()).unwrap();

        assert_eq!(context.changed_file_count, Some(1));
        let test_changes = build_test_args(&args, &context).changed.resolve().unwrap();
        assert_eq!(test_changes.unwrap().all_paths(), ["check.sh"]);
        assert_eq!(context.lintable_changed_files(), Some(Vec::new()));
    }

    #[cfg(unix)]
    #[test]
    fn review_validation_records_phases_on_the_command_runs() {
        use homeboy_core::observation::{phase_context, NewRunRecordBuilder, RunListFilter};

        crate::test_support::with_isolated_home(|home| {
            let source = tempfile::tempdir().unwrap();
            let root = source.path();
            homeboy_test_support::git::run(root, &["init"]);
            homeboy_test_support::git::run(root, &["config", "user.name", "Fixture"]);
            homeboy_test_support::git::run(root, &["config", "user.email", "fixture@example.test"]);
            std::fs::write(
                root.join("homeboy.json"),
                r#"{"id":"fixture","extensions":{"phase-fixture":{}}}"#,
            )
            .unwrap();
            homeboy_test_support::git::commit_all(root, "Configure fixture");
            let extension = home.path().join(".config/homeboy/extensions/phase-fixture");
            std::fs::create_dir_all(&extension).unwrap();
            std::fs::write(
                extension.join("phase-fixture.json"),
                r#"{"name":"phase-fixture","version":"1.0.0","lint":{"extension_script":"lint.sh"},"test":{"extension_script":"test.sh"},"build":{"extension_script":"build.sh","command_template":"bash {{script}}"}}"#,
            ).unwrap();
            homeboy_test_support::write_executable(
                extension.join("lint.sh"),
                "#!/bin/sh\nexit 0\n",
                0o755,
            )
            .unwrap();
            homeboy_test_support::write_executable(extension.join("test.sh"), "#!/bin/sh\nprintf '%s\\n' '{\"total\":1,\"passed\":1}' > \"$HOMEBOY_TEST_RESULTS_FILE\"\n", 0o755).unwrap();

            homeboy_test_support::write_executable(
                extension.join("build.sh"),
                "#!/bin/sh\nexit 0\n",
                0o755,
            )
            .unwrap();
            let store = ObservationStore::open_initialized().unwrap();
            let parent = store
                .start_run(NewRunRecordBuilder::new("agent-task").build())
                .unwrap();
            for kind in ["lint", "test", "build"] {
                let cli = TestCli::try_parse_from([
                    "homeboy",
                    kind,
                    "fixture",
                    "--path",
                    root.to_str().unwrap(),
                ])
                .unwrap();
                let (output, code) = {
                    let _parent = phase_context::for_run(&store, &parent.id);
                    run(cli.review).unwrap()
                };
                assert_eq!(code, 0, "{output}");
                let runs = store
                    .list_runs(RunListFilter {
                        kind: Some(kind.into()),
                        ..Default::default()
                    })
                    .unwrap();
                assert_eq!(runs.len(), 1);
                let report = store.phase_spans(&runs[0].id).unwrap();
                let phases: &[&str] = if kind == "build" {
                    &[
                        "build.workflow",
                        "build.resolve_command",
                        "build.resolve_scope",
                        "build.pre_build",
                        "build.execute",
                    ]
                } else {
                    &[
                        "resolve_review_scope",
                        "resolve_component",
                        "resolve_scope",
                        "setup_dependencies",
                        "extension.setup",
                        "tool.run",
                        "parse_results",
                    ]
                };
                for phase in phases {
                    assert!(
                        report.span(phase).is_some(),
                        "{kind} missing {phase}: {report:?}"
                    );
                }
                let parent_report = store.phase_spans(&parent.id).unwrap();
                assert_eq!(
                    parent_report.span(kind).unwrap().child_run_id.as_deref(),
                    Some(runs[0].id.as_str())
                );
                assert!(parent_report.span("tool.run").is_none());
            }
            let cli =
                Cli::try_parse_from(["homeboy", "runs", "hotspots", "--kind", "lint"]).unwrap();
            let Commands::Runs(args) = cli.command else {
                unreachable!()
            };
            let (result, code) = crate::commands::runs::run(args).unwrap();
            assert_eq!(code, 0);
            let result = serde_json::to_value(result).unwrap();
            assert!(result["payload"]["phase_hotspots"]["phases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["phase"] == "tool.run"));
        });
    }

    #[test]
    fn direct_review_lint_args_use_main_workflow_and_compact_summary() {
        let lint_args = |argv: &[&str]| {
            let cli = TestCli::try_parse_from(argv).expect("review lint should parse");
            let ReviewCommand::Lint(args) = cli.review.command.expect("lint subcommand") else {
                panic!("expected lint subcommand");
            };
            review_lint_args(args)
        };

        let args = lint_args(&["test", "lint", "homeboy"]);
        assert!(
            !args.should_use_self_check_dispatch(),
            "direct review lint must run the main lint workflow for every target form"
        );

        let args = lint_args(&["test", "lint", "homeboy", "--summary"]);
        assert!(args.summary);
        assert!(
            args.json_summary,
            "review lint --summary must suppress the full findings payload"
        );
    }

    #[test]
    fn local_review_setup_heartbeat_names_phase_current_elapsed_and_deadline() {
        let rendered = format_local_review_setup_progress(&LocalReviewSetupProgress {
            phase: "building",
            status: "heartbeat",
            component: "fixture",
            provider: Some("declared-provider"),
            current: Some("shared-component"),
            last_progress_ms_ago: Some(250),
            deadline_ms: 1_800_000,
            liveness: None,
        });

        assert_eq!(
            rendered,
            "[review] phase=building status=heartbeat component=fixture provider=declared-provider current=shared-component last_progress=250ms deadline=1800000ms"
        );
    }

    #[test]
    fn pr_comment_captures_stage_output_without_dropping_lint_findings() {
        let mut args = review_args_fixture();
        args.summary = false;
        args.report = Some("pr-comment".into());
        let context = ReviewExecutionContext {
            scope: "full".into(),
            changed_file_count: None,
            precomputed_changed_files: None,
        };
        let lint = build_lint_args(&args, &context);
        assert!(lint.summary, "lint runner must capture, not tee stdout");
        assert!(!lint.json_summary, "renderer still needs lint categories");
        assert!(build_test_args(&args, &context).json_summary);

        args.report = None;
        assert!(!build_lint_args(&args, &context).summary);
        assert!(!build_test_args(&args, &context).json_summary);
    }

    #[test]
    fn review_test_args_do_not_use_self_check_dispatch() {
        let args = review_args_fixture();
        let review_context = ReviewExecutionContext {
            scope: "full".to_string(),
            changed_file_count: None,
            precomputed_changed_files: None,
        };

        let test_args = build_test_args(&args, &review_context);

        assert!(test_args.skip_lint);
        assert!(
            !test_args.should_use_self_check_dispatch(&[]),
            "review test substep carries behavior flags and must not fall back to full self-check scripts"
        );
    }

    #[test]
    fn review_rejects_manual_configured_changelog_edits_only() {
        let review_context = ReviewExecutionContext {
            scope: "changed-since".to_string(),
            changed_file_count: Some(1),
            precomputed_changed_files: Some(git::ChangeSet::from_edited_paths([
                "CHANGELOG.md".to_string()
            ])),
        };
        let mut component = homeboy::core::component::Component {
            changelog_target: Some("CHANGELOG.md".to_string()),
            ..Default::default()
        };

        assert!(manual_changelog_edit(&component, &review_context).is_some());

        component.release.allow_manual_changelog_edits = true;
        assert!(manual_changelog_edit(&component, &review_context).is_none());

        component.release.allow_manual_changelog_edits = false;
        component.changelog_target = None;
        assert!(manual_changelog_edit(&component, &review_context).is_none());
    }

    #[test]
    fn direct_review_lint_rejects_a_manual_changelog_edit_before_ci_execution() {
        let mut args = lint::LintArgs::for_test("fixture", ".");
        args.changed.lab.since.precomputed_changed_files =
            Some(git::ChangeSet::from_edited_paths([
                "docs/changelog.md".to_string()
            ]));
        let component = homeboy::core::component::Component {
            local_path: ".".to_string(),
            changelog_target: Some("docs/changelog.md".to_string()),
            ..Default::default()
        };

        let error = guarded_review_lint_scope(&component, &args, None)
            .expect_err("CI lint must reject release-owned changelog edits");

        assert_eq!(
            error.code,
            homeboy::core::ErrorCode::ValidationInvalidArgument
        );
        assert!(error
            .message
            .contains("Homeboy generates changelog entries"));
        assert_eq!(error.details["field"], "changed-files");
        assert_eq!(error.details["id"], "docs/changelog.md");
    }

    #[test]
    fn direct_review_lint_guards_version_targets_but_allows_lockfile_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(root.as_ref())
                .try_execute(&args)
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(root.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        std::fs::write(root.join("package-lock.json"), "original lockfile").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "fixture"]);
        let mut component = homeboy::core::component::Component {
            local_path: root.to_str().unwrap().to_string(),
            version_targets: Some(vec![homeboy::core::component::VersionTarget {
                file: "package.json".to_string(),
                pattern: Some(r#""version"\s*:\s*"([0-9.]+)""#.to_string()),
                artifact_path: None,
            }]),
            ..Default::default()
        };
        let mut args = lint::LintArgs::for_test("fixture", root.to_str().unwrap());
        args.changed.changed_only = true;

        // Editing a manifest is allowed when its release-owned version is unchanged.
        std::fs::write(
            root.join("package.json"),
            r#"{"version":"1.0.0","description":"new metadata"}"#,
        )
        .unwrap();
        assert!(guarded_review_lint_scope(&component, &args, None).is_ok());

        // The changelog exemption must not exempt version targets as well.
        component.release.allow_manual_changelog_edits = true;
        std::fs::write(root.join("package.json"), r#"{"version":"1.0.1"}"#).unwrap();

        let error = guarded_review_lint_scope(&component, &args, None).unwrap_err();
        assert_eq!(
            error.code,
            homeboy::core::ErrorCode::ValidationInvalidArgument
        );
        assert!(error.message.contains("package.json"));
        assert!(error.message.contains("revert the manual bump"));

        // The same guard protects committed Cook candidates relative to their base.
        git(&["add", "."]);
        git(&["commit", "-m", "candidate"]);
        args.changed.changed_only = false;
        args.changed.lab.since.changed_since = Some("HEAD~1".to_string());
        assert!(guarded_review_lint_scope(&component, &args, None).is_err());
        component.release.manual_version_targets = vec!["package.json".to_string()];
        assert!(guarded_review_lint_scope(&component, &args, None).is_ok());

        component.release.manual_version_targets.clear();
        // Compare the lockfile-only candidate with the original fixture, not the
        // version-bumped commit (which would also report a manifest rollback).
        let baseline = homeboy_test_support::git::GitFixture::new(root.as_ref())
            .try_execute(&["rev-parse", "HEAD~1"])
            .unwrap();
        assert!(baseline.status.success());
        args.changed.lab.since.changed_since = Some(
            String::from_utf8(baseline.stdout)
                .unwrap()
                .trim()
                .to_string(),
        );
        std::fs::write(root.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        std::fs::write(root.join("package-lock.json"), "changed lockfile").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "lockfile candidate"]);
        assert!(guarded_review_lint_scope(&component, &args, None).is_ok());

        // Local --changed-since includes uncommitted edits; a committed CI diff
        // head selects only committed changes.
        std::fs::write(root.join("package.json"), r#"{"version":"1.0.2"}"#).unwrap();
        let error = guarded_review_lint_scope(&component, &args, None).unwrap_err();
        assert!(error.message.contains("package.json"));
        assert!(guarded_review_lint_scope(&component, &args, Some("HEAD")).is_ok());
    }

    #[test]
    fn direct_review_lint_guards_configured_plugin_and_composer_versions() {
        for (file, pattern, before, after) in [
            (
                "plugin.php",
                r"Version:\s*([0-9.]+)",
                "<?php /* Version: 1.0.0 */",
                "<?php /* Version: 1.0.1 */",
            ),
            (
                "composer.json",
                r#""version"\s*:\s*"([0-9.]+)""#,
                r#"{"version":"1.0.0"}"#,
                r#"{"version":"1.0.1"}"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for args in [
                vec!["init"],
                vec!["config", "user.email", "test@example.com"],
                vec!["config", "user.name", "Test"],
            ] {
                assert!(homeboy_test_support::git::GitFixture::new(root.as_ref())
                    .try_execute(&args)
                    .unwrap()
                    .status
                    .success());
            }
            std::fs::write(root.join(file), before).unwrap();
            for args in [vec!["add", "."], vec!["commit", "-m", "fixture"]] {
                assert!(homeboy_test_support::git::GitFixture::new(root.as_ref())
                    .try_execute(&args)
                    .unwrap()
                    .status
                    .success());
            }
            std::fs::write(root.join(file), after).unwrap();
            let mut component = homeboy::core::component::Component {
                local_path: root.to_str().unwrap().to_string(),
                version_targets: Some(vec![homeboy::core::component::VersionTarget {
                    file: file.to_string(),
                    pattern: Some(pattern.to_string()),
                    artifact_path: None,
                }]),
                ..Default::default()
            };
            let mut args = lint::LintArgs::for_test("fixture", root.to_str().unwrap());
            args.changed.changed_only = true;
            let error = guarded_review_lint_scope(&component, &args, None).unwrap_err();
            assert!(error.message.contains(file));
            assert!(error.message.contains("revert the manual bump"));
            component.release.manual_version_targets = vec![file.to_string()];
            assert!(guarded_review_lint_scope(&component, &args, None).is_ok());
        }
    }

    fn review_args_fixture() -> ReviewArgs {
        ReviewArgs {
            command: None,
            run_id: None,
            comp: PositionalComponentArgs {
                component: Some("fixture".to_string()),
                path: None,
            },
            extension_override: ExtensionOverrideArgs::default(),
            changed: ChangedScopeArgs {
                lab: LabChangedScopeArgs {
                    since: ChangedSinceArgs {
                        changed_since: None,
                        precomputed_changed_files: None,
                    },
                    lab_changed_files_json: None,
                },
                changed_only: false,
            },
            summary: false,
            ci_profile: None,
            ai: false,
            ai_timeout_seconds: 600,
            report: None,
            banner: Vec::new(),
            baseline_args: BaselineArgs::default(),
        }
    }
}
