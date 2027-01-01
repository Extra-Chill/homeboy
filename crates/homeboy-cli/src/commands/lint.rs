use clap::Args;

use homeboy::core::ci_profile;
use homeboy::core::git;
use homeboy::core::observation::{
    finding_records_from_lint, merge_metadata, ActiveObservation, NewFindingRecord, NewRunRecord,
    RunStatus,
};
use homeboy::core::validation_progress::validation_progress_metadata;
use homeboy_core::extension::lint::{
    apply_recorded_lint_findings, report, run_lint_fix, run_main_lint_workflow,
    run_self_check_lint_workflow_with_progress, LintCommandOutput, LintFixRequest,
    LintRunWorkflowArgs,
};
use homeboy_extension_contract::ExtensionCapability;

use super::source_command::{resolve_ci_job_for_command, resolve_source_context};
use super::utils::args::{
    BaselineArgs, ChangedScopeArgs, ExtensionOverrideArgs, LintSniffArgs, PositionalComponentArgs,
    SettingArgs,
};
use super::utils::response::{
    actionable_metadata_value_for_run_ref, attach_portable_review_error_run,
};
use super::CmdResult;
use crate::command_contract::{LabCommandContract, LINT_LAB_LABEL};
use crate::core::observation::{ObservedWorkflowRunner, WorkflowObservationAdapter};

#[derive(Args)]
pub struct LintArgs {
    #[command(flatten)]
    pub comp: PositionalComponentArgs,

    #[arg(long, hide = true)]
    pub release_readiness_source: Option<String>,

    #[command(flatten)]
    pub extension_override: ExtensionOverrideArgs,

    /// Return after durable handoff even when stdout is a terminal.
    #[arg(long)]
    pub no_wait: bool,

    /// Show compact summary instead of full output
    #[arg(long)]
    pub summary: bool,

    /// Lint only a single file (path relative to component root)
    #[arg(long)]
    pub file: Option<String>,

    /// Lint only files matching a repo-relative glob pattern
    #[arg(long)]
    pub glob: Option<String>,

    // Changed-file scoping. Shared changed-scope group (#11140) — one
    // declaration for `--changed-since`, `--changed-only`, the
    // caller-injected changeset, and the hidden Lab handoff payload. The
    // `--changed-since`/`--changed-only` conflict is owned by the group.
    #[command(flatten)]
    pub changed: ChangedScopeArgs,

    #[arg(skip)]
    pub force_main_workflow: bool,

    /// Run using env from a single extension-declared CI lint job.
    #[arg(long, value_name = "ID", conflicts_with = "fix")]
    pub ci_job: Option<String>,

    #[command(flatten)]
    pub sniff_filters: LintSniffArgs,

    /// Filter by category: security, i18n, yoda, whitespace
    #[arg(long)]
    pub category: Option<String>,

    /// Apply auto-fixable lint findings in place using the lint fixer pipeline.
    #[arg(long)]
    pub fix: bool,

    /// Apply Cook's recorded lint findings in a disposable checkout.
    #[arg(long, hide = true, requires = "fix")]
    pub recorded_findings: Option<String>,

    /// Override dirty-tree and foreign live worktree-holder write protection
    #[arg(long)]
    pub force: bool,

    #[command(flatten)]
    pub setting_args: SettingArgs,

    #[command(flatten)]
    pub baseline_args: BaselineArgs,

    // No `--summary` alias here: lint already declares `--summary` above as its
    // compact-output selector, and that is the field `review --summary` maps
    // onto for this phase. Aliasing it again collides in clap (#10428).
    /// Print compact machine-readable summary (for CI wrappers)
    #[arg(long)]
    pub json_summary: bool,
}

impl LintArgs {
    /// Canonical test fixture with explicit command target and no internal source.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(component: impl Into<String>, path: impl AsRef<std::path::Path>) -> Self {
        Self {
            comp: PositionalComponentArgs {
                component: Some(component.into()),
                path: Some(path.as_ref().to_string_lossy().into_owned()),
            },
            release_readiness_source: None,
            extension_override: ExtensionOverrideArgs::default(),
            no_wait: false,
            summary: false,
            file: None,
            glob: None,
            changed: ChangedScopeArgs::default(),
            force_main_workflow: false,
            ci_job: None,
            sniff_filters: LintSniffArgs::default(),
            category: None,
            fix: false,
            recorded_findings: None,
            force: false,
            setting_args: SettingArgs::default(),
            baseline_args: BaselineArgs::default(),
            json_summary: false,
        }
    }

    pub(crate) fn lab_contract(&self) -> Option<LabCommandContract> {
        if self.recorded_findings.is_some() {
            return Some(LabCommandContract::local_only(
                LINT_LAB_LABEL,
                "recorded fixes edit a disposable candidate checkout",
            ));
        }
        if self.baseline_args.ratchet {
            return Some(LabCommandContract::local_only(
                LINT_LAB_LABEL,
                "lint ratchets write source-owned baseline state on the controller",
            ));
        }
        if self.is_full_workspace_run()
            || self.changed.is_scoped()
            || self.file.is_some()
            || self.glob.is_some()
        {
            return Some(
                LabCommandContract::portable(
                    LINT_LAB_LABEL,
                    self.fix.then_some("--fix"),
                    true,
                    &[],
                )
                .release_gate(),
            );
        }

        None
    }

    fn is_full_workspace_run(&self) -> bool {
        self.changed.is_full_scope() && self.file.is_none() && self.glob.is_none()
    }

    pub(crate) fn should_use_self_check_dispatch(&self) -> bool {
        !self.fix
            && !self.force_main_workflow
            && self.ci_job.is_none()
            && !self.summary
            && self.is_full_workspace_run()
            && !self.sniff_filters.errors_only
            && self.sniff_filters.sniffs.is_none()
            && self.sniff_filters.exclude_sniffs.is_none()
            && self.category.is_none()
            && self.setting_args.setting.is_empty()
            && self.setting_args.setting_json.is_empty()
            && !self.baseline_args.baseline
            && !self.baseline_args.ignore_baseline
            && !self.baseline_args.ratchet
    }

    /// Whether the component's own `scripts.lint` runs this lint: either the
    /// run is the plain self-check shape, or no linked extension provides lint
    /// and the run asks for nothing only an extension can do. A script owns
    /// its scope, so a changed-file scope, summary, or baseline selection
    /// runs the whole script rather than failing for want of an extension
    /// (#16196).
    pub(crate) fn uses_component_script(
        &self,
        component: &homeboy::core::component::Component,
    ) -> homeboy::core::Result<bool> {
        if !component.has_script(ExtensionCapability::Lint) {
            return Ok(false);
        }
        if self.should_use_self_check_dispatch() {
            return Ok(true);
        }
        Ok(!self.fix
            && self.ci_job.is_none()
            && self.setting_args.setting.is_empty()
            && self.setting_args.setting_json.is_empty()
            && !homeboy::core::extension::resolve::has_linked_extension_for_capability(
                component,
                ExtensionCapability::Lint,
            )?)
    }

    /// Positional component id targeted by this run, if any (the
    /// `homeboy review lint <component>` form). Returns `None` when the component is
    /// auto-detected from the working directory.
    pub(crate) fn lab_offload_positional_component(&self) -> Option<String> {
        self.comp.component.clone()
    }

    /// Whether an explicit `--path` override was supplied. When present, the
    /// offload pipeline already syncs and remaps that path, so component-id
    /// based source resolution must not override it.
    pub(crate) fn lab_offload_has_path_override(&self) -> bool {
        self.comp.path.is_some()
    }
}

use homeboy_engine_primitives::phase_timing::{capture_spans, PhaseTimer, PhaseTimingReport};

pub fn run(args: LintArgs) -> CmdResult<LintCommandOutput> {
    run_with_preflight(args, PhaseTimingReport::default())
}

pub(super) fn run_with_preflight(
    args: LintArgs,
    mut preflight: PhaseTimingReport,
) -> CmdResult<LintCommandOutput> {
    let (source_ctx, phases) = capture_spans(|| {
        PhaseTimer::current().time("resolve_component", || {
            resolve_source_context(
                &args.comp,
                &args.setting_args,
                &args.extension_override,
                None,
            )
        })
    });
    let source_ctx = source_ctx?;
    preflight.spans.extend(phases.spans);

    if args.uses_component_script(&source_ctx.component)? {
        let runner =
            ObservedWorkflowRunner::create(format!("lint {} self-check", source_ctx.component_id))?;
        let observation = LintObservationAdapter::new(
            source_ctx.component_id.clone(),
            &source_ctx.source_path,
            lint_command_label(&source_ctx.component_id, &args),
            Some(runner.run_dir()),
        );
        let active_observation = ActiveObservation::start_best_effort(observation.start_record());
        if let Some(run) = &active_observation {
            run.record_preflight_phases(&preflight);
        }
        let run_id = active_observation
            .as_ref()
            .map(|observation| observation.run_id().to_string());
        if let Some(run_id) = run_id.as_deref() {
            runner.bind_run_id(run_id)?;
        }
        let workflow = run_self_check_lint_workflow_with_progress(
            &source_ctx.component,
            &source_ctx.source_path,
            source_ctx.component_id.clone(),
            args.json_summary,
            Some(runner.run_dir()),
            active_observation.as_ref(),
        );
        let scratch_succeeded = workflow
            .as_ref()
            .is_ok_and(|workflow| workflow.exit_code == 0);
        let workflow = runner
            .finish_with_scratch_outcome(
                active_observation,
                workflow,
                scratch_succeeded,
                |active, workflow| finish_lint_observation(active, &observation, workflow),
                |active, error| finish_lint_observation_error(active, &observation, error),
            )
            .map_err(|error| {
                attach_portable_review_error_run(
                    error,
                    args.release_readiness_source.is_some(),
                    run_id.as_deref(),
                    "lint",
                )
            })?;

        let (mut output, exit_code) = report::from_main_workflow(workflow);
        attach_lint_actionable(&mut output, run_id);
        return Ok((output, exit_code));
    }

    let (ctx, phases) = capture_spans(|| {
        PhaseTimer::current().time("resolve_component", || {
            resolve_source_context(
                &args.comp,
                &args.setting_args,
                &args.extension_override,
                Some(ExtensionCapability::Lint),
            )
        })
    });
    let ctx = ctx?;
    preflight.spans.extend(phases.spans);
    let effective_id = ctx.component_id.clone();
    let ci_job = resolve_ci_job_for_command(args.ci_job.as_deref(), &ctx.component, "lint")?;

    let typed_settings = ctx.resolved_settings().typed_overrides();
    // Ad hoc overrides are not part of the stored lint population key.
    let ratchet = args.baseline_args.ratchet
        && ci_job.is_none()
        && args.extension_override.extensions.is_empty()
        && !args.setting_args.has_overrides();

    if args.fix {
        return run_fix(args, &ctx, effective_id, typed_settings);
    }

    let runner = ObservedWorkflowRunner::create(format!("lint {}", effective_id))?;
    let observation = LintObservationAdapter::new(
        ctx.component_id.clone(),
        &ctx.source_path,
        lint_command_label(&effective_id, &args),
        Some(runner.run_dir()),
    );

    let active_observation = ActiveObservation::start_best_effort(observation.start_record());
    if let Some(run) = &active_observation {
        run.record_preflight_phases(&preflight);
    }
    let run_id = active_observation
        .as_ref()
        .map(|observation| observation.run_id().to_string());
    if let Some(run_id) = run_id.as_deref() {
        runner.bind_run_id(run_id)?;
    }
    let workflow = run_main_lint_workflow(
        &ctx.component,
        &ctx.source_path,
        LintRunWorkflowArgs {
            component_label: effective_id.clone(),
            component_id: ctx.component_id.clone(),
            path_override: args.comp.path.clone(),
            settings: typed_settings,
            summary: args.summary,
            file: args.file.clone(),
            glob: args.glob.clone(),
            changed_only: args.changed.changed_only,
            changed_since: args.changed.changed_since().map(str::to_string),
            precomputed_changed_files: args
                .changed
                .lab
                .resolve_for_source(&ctx.source_path)?
                .map(|changes| changes.lintable_paths()),
            sniff_filters: args.sniff_filters.to_lint_sniff_filters(),
            category: args.category.clone(),
            ci_env: ci_profile::ci_job_env(ci_job.as_ref()),
            baseline_flags: homeboy::core::engine::baseline::BaselineFlags {
                baseline: args.baseline_args.baseline,
                ignore_baseline: args.baseline_args.ignore_baseline,
                ratchet,
            },
            json_summary: args.json_summary,
        },
        runner.run_dir(),
    );
    let scratch_succeeded = workflow
        .as_ref()
        .is_ok_and(|workflow| workflow.exit_code == 0);
    let workflow = runner
        .finish_with_scratch_outcome(
            active_observation,
            workflow,
            scratch_succeeded,
            |active, workflow| finish_lint_observation(active, &observation, workflow),
            |active, error| finish_lint_observation_error(active, &observation, error),
        )
        .map_err(|error| {
            attach_portable_review_error_run(
                error,
                args.release_readiness_source.is_some(),
                run_id.as_deref(),
                "lint",
            )
        })?;

    let (mut output, exit_code) = report::from_main_workflow_with_ci_context(
        workflow,
        ci_profile::ci_context_for_job(ci_job.as_ref(), None),
    );
    attach_lint_actionable(&mut output, run_id);
    Ok((output, exit_code))
}

fn attach_lint_actionable(output: &mut LintCommandOutput, run_id: Option<String>) {
    if let Some(run_id) = run_id {
        output.actionable = Some(actionable_metadata_value_for_run_ref(
            run_id,
            "lint",
            "homeboy-lint",
        ));
    }
}

struct LintObservationAdapter {
    component_id: String,
    source_path: std::path::PathBuf,
    command: String,
    run_dir: Option<std::path::PathBuf>,
}

impl LintObservationAdapter {
    fn new(
        component_id: String,
        source_path: &std::path::Path,
        command: String,
        run_dir: Option<&homeboy::core::engine::run_dir::RunDir>,
    ) -> Self {
        Self {
            component_id,
            source_path: source_path.to_path_buf(),
            command,
            run_dir: run_dir.map(|run_dir| run_dir.path().to_path_buf()),
        }
    }

    fn run_dir_metadata(&self) -> serde_json::Value {
        self.run_dir
            .as_ref()
            .and_then(|path| {
                homeboy::core::engine::run_dir::RunDir::from_existing(path.clone()).ok()
            })
            .map(|run_dir| validation_progress_metadata(&run_dir))
            .unwrap_or_else(|| serde_json::json!({}))
    }
}

impl WorkflowObservationAdapter<homeboy_core::extension::lint::LintRunWorkflowResult>
    for LintObservationAdapter
{
    fn start_record(&self) -> NewRunRecord {
        homeboy::core::observation::NewRunRecordBuilder::new("lint")
            .component_id(self.component_id.clone())
            .command(self.command.clone())
            .cwd_path(&self.source_path)
            .current_homeboy_version()
            .metadata(serde_json::json!({
                "source": "homeboy review lint",
            }))
            .build()
    }

    fn success_status(
        &self,
        workflow: &homeboy_core::extension::lint::LintRunWorkflowResult,
    ) -> RunStatus {
        if workflow.status == "passed" {
            RunStatus::Pass
        } else {
            RunStatus::Fail
        }
    }

    fn success_metadata(
        &self,
        workflow: &homeboy_core::extension::lint::LintRunWorkflowResult,
    ) -> serde_json::Value {
        // The lint verdict travels with the run record so `runs show` and
        // `runs evidence` report the same failure as the lint envelope.
        let failure = report::lint_failure_evidence(workflow);
        let hints = failure.as_ref().and(workflow.hints.as_ref());
        let mut metadata = serde_json::json!({
            "exit_code": workflow.exit_code,
            "finding_count": workflow.findings.as_ref().map(Vec::len).unwrap_or(0),
            "producer_summaries": workflow.producer_summaries,
            "failure": failure,
            "hints": hints,
        });
        if let Some(fields) = metadata.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        metadata
    }

    fn success_findings(
        &self,
        run_id: &str,
        workflow: &homeboy_core::extension::lint::LintRunWorkflowResult,
    ) -> Vec<NewFindingRecord> {
        workflow
            .findings
            .as_ref()
            .map(|findings| finding_records_from_lint(run_id, findings))
            .unwrap_or_default()
    }
}

fn finish_lint_observation(
    active: ActiveObservation,
    adapter: &LintObservationAdapter,
    workflow: &homeboy_core::extension::lint::LintRunWorkflowResult,
) {
    let mut metadata = merge_metadata(
        active.initial_metadata().clone(),
        adapter.success_metadata(workflow),
    );
    metadata = merge_metadata(metadata, adapter.run_dir_metadata());
    let findings = adapter.success_findings(active.run_id(), workflow);
    active.record_findings(&findings);
    active.finish(adapter.success_status(workflow), Some(metadata));
}

fn finish_lint_observation_error(
    active: ActiveObservation,
    adapter: &LintObservationAdapter,
    error: &homeboy::core::Error,
) {
    let mut metadata = merge_metadata(
        active.initial_metadata().clone(),
        serde_json::json!({
            "observation_status": "error",
            "error": error.to_string(),
        }),
    );
    metadata = merge_metadata(metadata, adapter.run_dir_metadata());
    active.finish_error(Some(metadata));
}

fn lint_command_label(component_id: &str, args: &LintArgs) -> String {
    let mut parts = vec![
        "homeboy".to_string(),
        "lint".to_string(),
        component_id.to_string(),
    ];
    if let Some(path) = &args.comp.path {
        parts.push("--path".to_string());
        parts.push(path.clone());
    }
    if let Some(file) = &args.file {
        parts.push("--file".to_string());
        parts.push(file.clone());
    }
    if let Some(glob) = &args.glob {
        parts.push("--glob".to_string());
        parts.push(glob.clone());
    }
    if args.changed.changed_only {
        parts.push("--changed-only".to_string());
    }
    if let Some(changed_since) = args.changed.changed_since() {
        parts.push("--changed-since".to_string());
        parts.push(changed_since.to_string());
    }
    if args.force {
        parts.push("--force".to_string());
    }
    parts.join(" ")
}

/// Run `homeboy review lint --fix`: apply the extension-declared lint fixers in
/// place and report the applied changes through the lint output envelope.
///
/// Exit code semantics: autofixable findings should never fail the run, so
/// this path returns exit 0 unless the underlying fixer actually errored.
fn run_fix(
    args: LintArgs,
    ctx: &homeboy::core::engine::execution_context::ExecutionContext,
    component_label: String,
    settings: Vec<(String, serde_json::Value)>,
) -> CmdResult<LintCommandOutput> {
    let selected_files = match args.changed.resolve()? {
        None if args.changed.changed_only => Some(git::get_dirty_files(&ctx.component.local_path)?),
        resolved => resolved.map(|changes| changes.lintable_paths()),
    };

    let request = LintFixRequest {
        component: ctx.component.clone(),
        root: ctx.source_path.clone(),
        settings,
        selected_files,
        summary: args.summary || args.json_summary,
        file: args.file.clone(),
        glob: args.glob.clone(),
        sniff_filters: args.sniff_filters.to_lint_sniff_filters(),
        category: args.category.clone(),
        changed_since: args.changed.changed_since().map(str::to_string),
        force: args.force,
    };
    let run = if let Some(recorded) = args.recorded_findings {
        let findings: Vec<_> = serde_json::from_str(&recorded).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "recorded-findings",
                error.to_string(),
                None,
                None,
            )
        })?;
        apply_recorded_lint_findings(&request, &findings)?
    } else {
        run_lint_fix(request)?
    };

    Ok(report::from_lint_fix(component_label, run))
}

#[cfg(test)]
mod tests {
    use super::{LintArgs, LintObservationAdapter};
    use crate::core::observation::WorkflowObservationAdapter;
    use clap::Parser;
    use homeboy::core::engine::run_dir::RunDir;
    use homeboy_core::extension::lint as extension_lint;
    use homeboy_core::extension::lint::report;
    use homeboy_core::extension::lint::LintFixRun;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        lint: LintArgs,
    }

    #[test]
    fn self_check_dispatch_only_allows_unscoped_default_lint() {
        let default = TestCli::try_parse_from(["lint", "homeboy"])
            .expect("default lint should parse")
            .lint;
        assert!(default.should_use_self_check_dispatch());

        for argv in [
            vec!["lint", "homeboy", "--changed-since", "origin/main"],
            vec!["lint", "homeboy", "--changed-only"],
            vec!["lint", "homeboy", "--file", "src/lib.rs"],
            vec!["lint", "homeboy", "--glob", "src/**/*.rs"],
            vec!["lint", "homeboy", "--errors-only"],
            vec!["lint", "homeboy", "--sniffs", "Generic.Security"],
            vec!["lint", "homeboy", "--category", "security"],
            vec!["lint", "homeboy", "--summary"],
            vec!["lint", "homeboy", "--setting", "mode=strict"],
            vec!["lint", "homeboy", "--baseline"],
        ] {
            let args = TestCli::try_parse_from(argv.clone())
                .unwrap_or_else(|error| panic!("lint args should parse for {argv:?}: {error}"))
                .lint;
            assert!(
                !args.should_use_self_check_dispatch(),
                "scoped or behavior-changing args must use main lint workflow: {argv:?}"
            );
        }
    }

    #[test]
    fn script_only_component_lints_with_its_script_on_scoped_review_shapes() {
        let component: homeboy::core::component::Component = serde_json::from_value(
            serde_json::json!({"id": "fixture", "scripts": {"lint": ["true"]}}),
        )
        .expect("script-only component");

        for argv in [
            vec!["lint", "fixture"],
            vec!["lint", "fixture", "--changed-since", "origin/main"],
            vec!["lint", "fixture", "--summary"],
            vec!["lint", "fixture", "--baseline"],
        ] {
            let args = TestCli::try_parse_from(argv.clone())
                .expect("lint args should parse")
                .lint;
            assert!(
                args.uses_component_script(&component).expect("probe"),
                "scripts.lint must own {argv:?}"
            );
        }
        let mut review = TestCli::try_parse_from(["lint", "fixture"])
            .expect("lint args should parse")
            .lint;
        review.force_main_workflow = true;
        assert!(review.uses_component_script(&component).expect("probe"));

        for argv in [
            vec!["lint", "fixture", "--fix"],
            vec!["lint", "fixture", "--setting", "mode=strict"],
        ] {
            let args = TestCli::try_parse_from(argv.clone())
                .expect("lint args should parse")
                .lint;
            assert!(
                !args.uses_component_script(&component).expect("probe"),
                "extension-only lint behavior must not run the script: {argv:?}"
            );
        }
    }

    #[test]
    fn file_scoped_lint_has_lab_contract() {
        let args = TestCli::try_parse_from(["lint", "homeboy", "--file", "src/lib.rs"])
            .expect("file lint should parse")
            .lint;

        let contract = args.lab_contract().expect("file lint should offload");

        assert_eq!(contract.hot_label, crate::command_contract::LINT_LAB_LABEL);
        assert_eq!(
            contract.portability,
            crate::command_contract::LabCommandPortability::Portable
        );
    }

    #[test]
    fn lint_observation_keeps_run_dir_out_of_initial_metadata() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = RunDir::create().expect("run dir");
        let adapter = LintObservationAdapter::new(
            "homeboy".to_string(),
            dir.path(),
            "homeboy review lint homeboy".to_string(),
            Some(&run_dir),
        );

        let record = <LintObservationAdapter as WorkflowObservationAdapter<
            extension_lint::LintRunWorkflowResult,
        >>::start_record(&adapter);

        assert!(record.metadata_json.get("run_dir").is_none());
    }

    #[test]
    fn lint_fix_report_never_fails_and_recommends_rerun_only_after_applied_fixes() {
        // #1507: autofixable findings never fail the run, even when --fix
        // modifies files.
        for (applied, files_modified) in [(true, 3), (false, 0)] {
            let run = LintFixRun {
                applied,
                files_modified,
                changed_files: (0..files_modified)
                    .map(|i| format!("src/file_{i}.rs"))
                    .collect(),
                ..LintFixRun::default()
            };
            let (output, exit_code) = report::from_lint_fix("demo".to_string(), run);

            assert_eq!(exit_code, 0);
            assert!(output.passed);
            let autofix = output.autofix.as_ref().expect("autofix populated");
            assert_eq!(autofix.files_modified, files_modified);
            assert_eq!(autofix.rerun_recommended, applied);
            let hints = output.hints.as_ref().expect("hints populated");
            assert_eq!(
                hints.iter().any(|h| h.contains("homeboy review lint demo")),
                applied,
                "{hints:?}"
            );
        }
    }
}
