//! `homeboy rig` command — CLI surface for the rig primitive.
//!
//! One subcommand per lifecycle step: list, show, up, check, down, status,
//! install.

mod install;
mod output;

pub use output::RigCommandOutput;

use clap::{Args, Subcommand};

use homeboy::core::error::posix_quote_arg;
use homeboy::rig;
use homeboy::runner::runners;

use self::install::{RigInstallArgs, RigInstallCommand};
use self::output::{
    RigCheckOutput, RigDownOutput, RigListOutput, RigShowOutput, RigSourceSummary, RigStatusOutput,
    RigSummary, RigUpOutput, RigUpPlanOutput, RigUpPlanStep,
};
use super::utils::args::SettingArgs;
use super::{CmdResult, CommandReport};
use crate::command_contract::{
    CommandPortabilityContract, LabCommandContract, LAB_NO_EXTRA_CAPABILITIES, RIG_CHECK_LAB_LABEL,
    RIG_SOURCE_MANAGEMENT_LAB_LABEL, RIG_SOURCE_MANAGEMENT_LAB_UNSUPPORTED_REASON,
    RIG_UP_LAB_UNSUPPORTED_REASON,
};
use std::path::Path;

#[derive(Args)]
pub struct RigArgs {
    #[command(subcommand)]
    command: RigCommand,
}

const RIG_UP_SOURCE_LOCAL_REASON: &str =
    "`rig up --source` runs a local package and cannot be used with --runner or --placement lab.";

impl RigArgs {
    pub(crate) fn is_hot_resource_command(&self) -> bool {
        matches!(
            self.command,
            RigCommand::Up { .. }
                | RigCommand::Check {
                    static_only: false,
                    ..
                }
        )
    }

    pub(crate) fn is_runner_source_management_command(&self) -> bool {
        matches!(self.command, RigCommand::Install(_))
    }

    pub(crate) fn source_list_json(&self) -> Option<bool> {
        match &self.command {
            RigCommand::Install(RigInstallArgs {
                command: Some(RigInstallCommand::List(args)),
                ..
            }) => Some(args.json),
            _ => None,
        }
    }

    pub(crate) fn runner_install_request(&self) -> Option<(&str, Option<&str>, bool)> {
        match &self.command {
            RigCommand::Install(RigInstallArgs {
                command: None,
                source: Some(source),
                id,
                all,
                ..
            }) => Some((source, id.as_deref(), *all)),
            _ => None,
        }
    }

    pub(crate) fn validate_source_placement(
        &self,
        runner: Option<&str>,
        placement: homeboy::cli_surface::Placement,
    ) -> homeboy::core::Result<()> {
        if matches!(
            self.command,
            RigCommand::Up {
                source: Some(_),
                ..
            }
        ) && (runner.is_some() || placement == homeboy::cli_surface::Placement::Lab)
        {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "source",
                RIG_UP_SOURCE_LOCAL_REASON,
                None,
                None,
            ));
        }
        Ok(())
    }

    pub(crate) fn up_dry_run_rig_id(&self) -> Option<&str> {
        match &self.command {
            RigCommand::Up {
                rig_id,
                dry_run: true,
                source: None,
                refs,
                ..
            } if refs.is_empty() => Some(rig_id),
            _ => None,
        }
    }

    pub(crate) fn portability_contract(&self) -> CommandPortabilityContract {
        let portable_target = match &self.command {
            RigCommand::Check {
                target,
                static_only: false,
                ..
            } => Some((target.as_str(), RIG_CHECK_LAB_LABEL)),
            RigCommand::Up {
                source: Some(_), ..
            } => {
                return CommandPortabilityContract::lab(LabCommandContract::local_only(
                    "rig up",
                    RIG_UP_SOURCE_LOCAL_REASON,
                ));
            }
            RigCommand::Up {
                rig_id,
                source: None,
                ..
            } if disposable_rig(rig_id) => Some((rig_id.as_str(), "rig up")),
            _ => None,
        };
        if let Some((target, label)) = portable_target {
            let contract = if rig_check_uses_linked_local_source(target) {
                LabCommandContract::explicit_runner(label, None, false, LAB_NO_EXTRA_CAPABILITIES)
            } else {
                LabCommandContract::portable_workload(label, None, false, LAB_NO_EXTRA_CAPABILITIES)
            };
            return CommandPortabilityContract::lab(contract);
        }
        if self.is_hot_resource_command() {
            return CommandPortabilityContract::lab(LabCommandContract::local_only(
                "rig up",
                RIG_UP_LAB_UNSUPPORTED_REASON,
            ));
        }
        if self.is_runner_source_management_command() {
            return CommandPortabilityContract::lightweight_lab(LabCommandContract::local_only(
                RIG_SOURCE_MANAGEMENT_LAB_LABEL,
                RIG_SOURCE_MANAGEMENT_LAB_UNSUPPORTED_REASON,
            ));
        }
        CommandPortabilityContract::none()
    }
}

fn disposable_rig(rig_id: &str) -> bool {
    homeboy::core::paths::homeboy()
        .and_then(|root| rig::load(&root, rig_id))
        .is_ok_and(|spec| spec.is_disposable())
}

fn rig_check_uses_linked_local_source(rig_id: &str) -> bool {
    if std::path::Path::new(rig_id).exists() {
        return true;
    }
    rig::read_source_metadata(rig_id).is_some_and(|source| source.linked)
}

#[derive(Subcommand)]
enum RigCommand {
    /// List all declared rigs
    List,
    /// Show a rig spec, or a rig.json file's normalized spec with --resolved
    Show {
        /// Rig ID, or with --resolved a path to a rig.json file
        target: String,
        /// Read the rig.json at TARGET and resolve its local `extends` chain
        /// into the normalized, hashed rig document.
        #[arg(long)]
        resolved: bool,
        /// Directory that inherited templates must remain within. Defaults to the package root for rigs/<id>/rig.json, otherwise the rig directory.
        #[arg(long, requires = "resolved")]
        source_root: Option<std::path::PathBuf>,
    },
    /// Materialize a rig: run its `up` pipeline. Idempotent, so re-running it
    /// repairs declared drift.
    Up {
        /// Rig ID
        rig_id: String,
        /// Load this rig from a local package directory without installing it.
        #[arg(long, value_name = "PACKAGE", conflicts_with = "dry_run")]
        source: Option<String>,
        /// Materialize a component at a PR URL/number, branch, or SHA (repeatable).
        #[arg(long = "ref", value_name = "COMPONENT=REF")]
        refs: Vec<String>,
        /// Build an execution plan without running the rig.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        setting_args: SettingArgs,
    },
    /// Run a rig's `check` pipeline and report health
    Check {
        /// Rig ID, local package path, or direct rig.json path
        target: String,
        /// Select a rig from a local package path containing multiple rigs
        #[arg(long)]
        id: Option<String>,
        /// Override the rig's primary component checkout path for this check.
        /// Uses bench.default_component when present, otherwise the rig's only component.
        #[arg(long, value_name = "CHECKOUT", conflicts_with = "static_only")]
        path: Option<String>,
        /// Run only the env-independent package lint (conflict markers, JSON
        /// validity, `extends` materialization): no requirements and no live
        /// probes. This is the entry point CI uses where no checkouts exist.
        #[arg(long = "static")]
        static_only: bool,
        /// With --static, lint every rig and package-level manifest under the
        /// local package path (or the package owning a rig.json path).
        #[arg(long, requires = "static_only", conflicts_with = "id")]
        all: bool,
    },
    /// Tear down a rig: stop services and run its `down` pipeline
    Down {
        /// Rig ID
        rig_id: String,
        #[command(flatten)]
        setting_args: SettingArgs,
    },
    /// Show current state of a rig: running services, last up/check
    Status {
        /// Rig ID
        rig_id: String,
    },
    /// Install rigs from a local package path or git URL, or manage installed sources
    Install(RigInstallArgs),
}

pub(crate) fn source_list_command_run(args: RigArgs) -> super::output_runtime::CommandRun {
    use super::output_runtime::CommandRun;
    use super::utils::response::map_cmd_result_to_json;

    let result = run(args);
    let summary = match &result {
        Ok((RigCommandOutput::Sources(output), _)) => match &output.report {
            output::RigSourcesReport::List(report) => Some(install::render_list(report)),
            _ => None,
        },
        _ => None,
    };
    let (payload, exit_code) = map_cmd_result_to_json(result);
    match summary {
        Some(summary) if payload.is_ok() => {
            CommandRun::from_raw_stdout("rig", Ok(summary), exit_code, Some(payload))
        }
        _ => CommandRun::from_stdout_result(payload, exit_code),
    }
}

pub fn run(args: RigArgs) -> CmdResult<RigCommandOutput> {
    // Boundary: one `homeboy rig` invocation is one unit of work, so the config
    // root is resolved exactly once here and handed to the handlers that read
    // the rig registry. Nothing under this point resolves again (#7505).
    let roots = homeboy::core::paths::PathRoots::from_environment()?;
    let config_root = roots.config();
    match args.command {
        RigCommand::List => list(config_root),
        RigCommand::Show {
            target,
            resolved: false,
            ..
        } => show(config_root, &target),
        RigCommand::Show {
            target,
            resolved: true,
            source_root,
        } => show_resolved(Path::new(&target), source_root.as_deref()),
        RigCommand::Up {
            rig_id,
            source,
            dry_run,
            refs,
            setting_args,
        } => up(
            config_root,
            &rig_id,
            source.as_deref(),
            dry_run,
            &refs,
            &setting_args,
        ),
        RigCommand::Check {
            target,
            id,
            static_only: true,
            all,
            ..
        } => check_static(config_root, &target, id.as_deref(), all),
        RigCommand::Check {
            target, id, path, ..
        } => check(config_root, &target, id.as_deref(), path.as_deref()),
        RigCommand::Down {
            rig_id,
            setting_args,
        } => down(config_root, &rig_id, &setting_args),
        RigCommand::Status { rig_id } => status(config_root, &rig_id),
        RigCommand::Install(args) => install::run(args),
    }
}

fn show_resolved(
    rig_path: &std::path::Path,
    source_root: Option<&std::path::Path>,
) -> CmdResult<RigCommandOutput> {
    let report = match source_root {
        Some(source_root) => rig::materialize_rig_resource(rig_path, source_root)?,
        None => rig::materialize_rig_resource_with_default_source_root(rig_path)?,
    };
    Ok((
        RigCommandOutput::Materialize(CommandReport {
            command: "rig.show.resolved",
            report,
        }),
        0,
    ))
}

/// The package root `rig check --static --all` lints: a rig.json path resolves
/// to the package that owns it, a directory is linted as given.
fn rig_package_lint_root(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_file() && path.file_name().and_then(|name| name.to_str()) == Some("rig.json") {
        if path
            .parent()
            .and_then(|parent| parent.parent())
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("rigs")
        {
            return path
                .parent()
                .and_then(|parent| parent.parent())
                .and_then(|parent| parent.parent())
                .unwrap_or(path)
                .to_path_buf();
        }
        return path.parent().unwrap_or(path).to_path_buf();
    }
    path.to_path_buf()
}

fn list(config_root: &Path) -> CmdResult<RigCommandOutput> {
    let rigs = rig::list(config_root)?;
    let summaries = rigs
        .into_iter()
        .map(|r| {
            let mut pipelines: Vec<String> = r.pipeline.keys().cloned().collect();
            pipelines.sort();
            let declared_id = rig::declared_id(config_root, &r.id)?;
            Ok(RigSummary {
                source: rig::read_source_metadata(&r.id).map(|source| RigSourceSummary {
                    source: source.source,
                    package_path: source.package_path,
                    rig_path: source.rig_path,
                    linked: source.linked,
                    source_revision: source.source_revision,
                }),
                id: r.id,
                declared_id,
                description: r.description,
                component_count: r.components.len(),
                service_count: r.services.len(),
                pipelines,
            })
        })
        .collect::<homeboy::core::Result<Vec<_>>>()?;

    Ok((RigCommandOutput::List(RigListOutput::new(summaries)), 0))
}

fn show(config_root: &Path, rig_id: &str) -> CmdResult<RigCommandOutput> {
    let rig = rig::load(config_root, rig_id)?;
    let resources = rig::expand::expand_resources(&rig);
    Ok((
        RigCommandOutput::Show(Box::new(RigShowOutput {
            command: "rig.show",
            rig,
            resources,
        })),
        0,
    ))
}

fn up(
    config_root: &Path,
    rig_id: &str,
    source: Option<&str>,
    dry_run: bool,
    refs: &[String],
    setting_args: &SettingArgs,
) -> CmdResult<RigCommandOutput> {
    let rig = match source {
        Some(package) if Path::new(package).is_dir() => {
            rig::load_local_source(package, Some(rig_id))?
        }
        Some(package) => {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "source",
                "rig up --source requires a local package directory",
                Some(package.to_string()),
                None,
            ));
        }
        None => rig::load(config_root, rig_id)?,
    };
    if dry_run {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "dry_run",
            "rig up --dry-run requires --runner <runner-id> so Homeboy can emit a portable runner exec plan",
            Some(rig_id.to_string()),
            None,
        ));
    }
    let mut overrides = std::collections::BTreeMap::new();
    for value in refs {
        let (id, reference) = value
            .split_once('=')
            .filter(|(id, reference)| !id.is_empty() && !reference.is_empty())
            .ok_or_else(|| {
                homeboy::core::Error::validation_invalid_argument(
                    "ref",
                    "expected COMPONENT=REF",
                    Some(value.clone()),
                    None,
                )
            })?;
        if overrides
            .insert(id.to_string(), reference.to_string())
            .is_some()
        {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "ref",
                "duplicate component ref override",
                Some(id.to_string()),
                None,
            ));
        }
    }
    let mut settings = materialized_setting_env_args(setting_args)?;
    let mut merged = serde_json::Map::new();
    merged.extend(setting_args.settings_profile_json_overrides()?);
    merged.extend(
        setting_args
            .settings_overrides()?
            .into_iter()
            .map(|(key, value)| (key, serde_json::Value::String(value))),
    );
    merged.extend(setting_args.settings_json_overrides()?);
    // Only when settings were given, so a caller's exported value survives.
    if !merged.is_empty() {
        settings.push((
            "HOMEBOY_SETTINGS_JSON".into(),
            serde_json::Value::Object(merged).to_string(),
        ));
    }
    let report = rig::run_up_with_refs_and_settings(&rig, &overrides, &settings)?;
    let exit_code = if report.success { 0 } else { 1 };
    Ok((
        RigCommandOutput::Up(RigUpOutput {
            command: "rig.up",
            report,
        }),
        exit_code,
    ))
}

pub(crate) fn up_runner_exec_plan(
    config_root: &Path,
    rig_id: &str,
    runner_id: &str,
) -> CmdResult<RigCommandOutput> {
    let rig = rig::load(config_root, rig_id)?;
    let homeboy_binary = runners::runner_homeboy_path_for_command(
        runner_id,
        "rig up --dry-run --runner command plan",
    )?;
    let steps = command_only_up_steps(&rig, runner_id, &homeboy_binary)?;
    let commands = steps
        .iter()
        .map(|step| step.runner_exec_command.clone())
        .collect();
    eprintln!(
        "Rig up plan: runner `{runner_id}` will execute nested Homeboy commands with `{homeboy_binary}`."
    );
    Ok((
        RigCommandOutput::UpPlan(RigUpPlanOutput {
            command: "rig.up.plan",
            rig_id: rig.id,
            runner_id: runner_id.to_string(),
            selected_homeboy_binary: homeboy_binary,
            portable: true,
            steps,
            commands,
        }),
        0,
    ))
}

fn command_only_up_steps(
    rig: &rig::RigSpec,
    runner_id: &str,
    homeboy_binary: &str,
) -> homeboy::core::Result<Vec<RigUpPlanStep>> {
    if !rig.services.is_empty()
        || !rig.resources.is_empty()
        || !rig.symlinks.is_empty()
        || !rig.shared_paths.is_empty()
    {
        return Err(non_portable_up_error(&rig.id));
    }

    let Some(steps) = rig.pipeline.get("up") else {
        return Ok(Vec::new());
    };
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| match step {
            rig::PipelineStep::Command {
                cmd,
                cwd,
                env,
                label,
                ..
            } => {
                let mut env_pairs = env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>();
                env_pairs.sort();
                let mut argv = vec![
                    homeboy_binary.to_string(),
                    "runner".to_string(),
                    "exec".to_string(),
                    runner_id.to_string(),
                ];
                if let Some(cwd) = cwd {
                    argv.push("--cwd".to_string());
                    argv.push(cwd.clone());
                }
                for pair in &env_pairs {
                    argv.push("--env".to_string());
                    argv.push(pair.clone());
                }
                argv.extend([
                    "--".to_string(),
                    "sh".to_string(),
                    "-c".to_string(),
                    cmd.clone(),
                ]);
                Ok(RigUpPlanStep {
                    label: label
                        .clone()
                        .unwrap_or_else(|| format!("command[{}]", index + 1)),
                    command: cmd.clone(),
                    cwd: cwd.clone(),
                    env: env_pairs,
                    runner_exec_command: shell_join(&argv),
                })
            }
            _ => Err(non_portable_up_error(&rig.id)),
        })
        .collect()
}

fn non_portable_up_error(rig_id: &str) -> homeboy::core::Error {
    homeboy::core::Error::validation_invalid_argument(
        "rig_id",
        "rig up --dry-run --runner only plans command-only rigs; service, resource, symlink, shared-path, and typed pipeline steps still run locally through rig up",
        Some(rig_id.to_string()),
        None,
    )
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| posix_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn check(
    config_root: &Path,
    target: &str,
    id: Option<&str>,
    path_override: Option<&str>,
) -> CmdResult<RigCommandOutput> {
    let mut rig = load_check_target(config_root, target, id)?;
    if let Some(path) = path_override {
        apply_check_path_override(&mut rig, path)?;
    }
    let report = rig::run_check(&rig)?;
    if let Some(path) = path_override {
        if let Some((component_id, _)) = rig
            .components
            .iter()
            .find(|(_, component)| component.path == path)
        {
            rig::record_effective_component_path(&rig.id, component_id, path)?;
        }
    }
    let exit_code = if report.success { 0 } else { 1 };
    Ok((
        RigCommandOutput::Check(RigCheckOutput {
            command: "rig.check",
            report,
        }),
        exit_code,
    ))
}

fn check_static(
    config_root: &Path,
    target: &str,
    id: Option<&str>,
    all: bool,
) -> CmdResult<RigCommandOutput> {
    if all {
        let root = rig_package_lint_root(std::path::Path::new(target));
        if !root.is_dir() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "target",
                "rig check --static --all requires a local package directory or rig.json path",
                Some(target.to_string()),
                None,
            ));
        }
        let pipeline = rig::lint::run_package_lint_at(&root)?;
        let success = pipeline.failed == 0;
        return Ok((
            RigCommandOutput::Check(RigCheckOutput {
                command: "rig.check.static",
                report: homeboy::rig::CheckReport {
                    component_refs: Default::default(),
                    rig_id: root.to_string_lossy().to_string(),
                    run_id: None,
                    pipeline,
                    success,
                    artifact_index: None,
                },
            }),
            if success { 0 } else { 1 },
        ));
    }

    let rig = load_check_target(config_root, target, id)?;
    let report = rig::run_lint(&rig)?;
    let exit_code = if report.success { 0 } else { 1 };
    Ok((
        RigCommandOutput::Check(RigCheckOutput {
            command: "rig.check.static",
            report,
        }),
        exit_code,
    ))
}

/// Load the rig a `rig check` targets: a local package / rig.json path, or an
/// installed rig ID (which takes no `--id`).
fn load_check_target(
    config_root: &Path,
    target: &str,
    id: Option<&str>,
) -> homeboy::core::Result<rig::RigSpec> {
    if std::path::Path::new(target).exists() {
        return rig::load_local_source(target, id);
    }
    if id.is_some() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "id",
            "--id is only valid when checking a local package path",
            id.map(str::to_string),
            None,
        ));
    }
    rig::load(config_root, target)
}

fn apply_check_path_override(rig: &mut rig::RigSpec, path: &str) -> homeboy::core::Result<()> {
    if path.trim().is_empty() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "path",
            "--path requires a non-empty component checkout path",
            Some(path.to_string()),
            None,
        ));
    }

    let component_id = if let Some(component_id) = rig
        .bench
        .as_ref()
        .and_then(|bench| bench.default_component.as_deref())
        .filter(|component_id| !component_id.trim().is_empty())
    {
        component_id.to_string()
    } else if rig.components.len() == 1 {
        rig.components
            .keys()
            .next()
            .expect("one component key")
            .to_string()
    } else {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "path",
            "rig check --path can only infer a target component when the rig declares bench.default_component or exactly one component",
            Some(path.to_string()),
            Some(vec![
                "Add bench.default_component to the rig spec".to_string(),
            ]),
        ));
    };

    let Some(component) = rig.components.get_mut(&component_id) else {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "bench.default_component",
            format!(
                "rig '{}' declares bench.default_component '{}' but no matching component exists",
                rig.id, component_id
            ),
            Some(component_id),
            None,
        ));
    };
    component.path = path.to_string();
    Ok(())
}

fn down(
    config_root: &Path,
    rig_id: &str,
    setting_args: &SettingArgs,
) -> CmdResult<RigCommandOutput> {
    let rig = rig::load(config_root, rig_id)?;
    let settings = materialized_setting_env_args(setting_args)?;
    let report = rig::run_down_with_settings(&rig, &settings)?;
    let exit_code = if report.success { 0 } else { 1 };
    Ok((
        RigCommandOutput::Down(RigDownOutput {
            command: "rig.down",
            report,
        }),
        exit_code,
    ))
}

fn materialized_setting_env_args(
    setting_args: &SettingArgs,
) -> homeboy::core::Result<Vec<(String, String)>> {
    let mut settings = Vec::new();
    settings.extend(
        setting_args
            .settings_profile_json_overrides()?
            .into_iter()
            .map(|(key, value)| (key, value.to_string())),
    );
    settings.extend(setting_args.settings_overrides()?);
    settings.extend(
        setting_args
            .settings_json_overrides()?
            .into_iter()
            .map(|(key, value)| (key, value.to_string())),
    );
    Ok(settings)
}

fn status(config_root: &Path, rig_id: &str) -> CmdResult<RigCommandOutput> {
    let rig = rig::load(config_root, rig_id)?;
    let report = rig::run_status(&rig)?;
    Ok((
        RigCommandOutput::Status(RigStatusOutput {
            command: "rig.status",
            report,
        }),
        0,
    ))
}

#[cfg(test)]
mod tests {
    /// The isolated home each test below installs, named as a config root.
    ///
    /// A test is the entry point for its own unit of work, so resolving once
    /// here is a boundary resolution (#7505).
    fn test_config_root() -> std::path::PathBuf {
        homeboy::core::paths::homeboy().expect("config root")
    }

    use super::*;
    use clap::Parser;
    use std::fs;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        rig: RigArgs,
    }

    #[test]
    fn disposable_up_contract_and_settings_environment() {
        crate::test_support::with_isolated_home(|home| {
            let output = home.path().join("settings.json");
            write_rig(
                home.path(),
                "disposable",
                serde_json::json!({
                    "id": "disposable", "lifecycle": {"mode": "disposable"},
                    "pipeline": {"up": [{"kind": "command", "command": format!("printf '%s' \"$HOMEBOY_SETTINGS_JSON\" > '{}'", output.display())}]}
                }),
            );
            let cli = TestCli::try_parse_from([
                "homeboy",
                "up",
                "disposable",
                "--setting",
                "name=fan",
                "--setting-json",
                "journeys=[\"ratings\"]",
            ])
            .unwrap();
            assert_eq!(
                cli.rig.portability_contract(),
                CommandPortabilityContract::lab(LabCommandContract::portable_workload(
                    "rig up",
                    None,
                    false,
                    LAB_NO_EXTRA_CAPABILITIES
                ))
            );
            let RigCommand::Up { setting_args, .. } = cli.rig.command else {
                panic!()
            };
            let (_, code) = up(
                &test_config_root(),
                "disposable",
                None,
                false,
                &[],
                &setting_args,
            )
            .unwrap();
            assert_eq!(code, 0);
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(output).unwrap()).unwrap();
            assert_eq!(
                json,
                serde_json::json!({"name": "fan", "journeys": ["ratings"]})
            );
        });
    }

    #[test]
    fn persistent_up_stays_local_and_disposable_services_are_rejected() {
        crate::test_support::with_isolated_home(|home| {
            write_rig(
                home.path(),
                "persistent",
                serde_json::json!({"id": "persistent"}),
            );
            let cli = TestCli::try_parse_from(["homeboy", "up", "persistent"]).unwrap();
            assert_eq!(
                cli.rig.portability_contract(),
                CommandPortabilityContract::lab(LabCommandContract::local_only(
                    "rig up",
                    RIG_UP_LAB_UNSUPPORTED_REASON
                ))
            );
            write_rig(
                home.path(),
                "invalid",
                serde_json::json!({
                    "id": "invalid", "lifecycle": {"mode": "disposable"},
                    "services": {"web": {"kind": "command", "command": "sleep 1"}}
                }),
            );
            let error = rig::load(&test_config_root(), "invalid").unwrap_err();
            assert!(
                error.message.contains("must not declare services"),
                "{error:?}"
            );
        });
    }

    #[test]
    fn check_path_override_uses_bench_default_component() {
        crate::test_support::with_isolated_home(|home| {
            let declared_component = tempfile::TempDir::new().expect("declared component");
            let override_component = tempfile::TempDir::new().expect("override component");
            fs::write(override_component.path().join("ready.txt"), "ready").expect("marker");
            write_rig(
                home.path(),
                "studio-bfb",
                serde_json::json!({
                    "id": "studio-bfb",
                    "components": {
                        "studio": { "path": declared_component.path() },
                        "helper": { "path": declared_component.path() }
                    },
                    "bench": { "default_component": "studio" },
                    "requirements": {
                        "filesystem_assertions": [
                            {
                                "kind": "file",
                                "path": "${components.studio.path}/ready.txt"
                            }
                        ]
                    }
                }),
            );

            let (_output, exit_code) = check(
                &test_config_root(),
                "studio-bfb",
                None,
                Some(&override_component.path().to_string_lossy()),
            )
            .expect("rig check should use --path override");

            assert_eq!(exit_code, 0);
        });
    }

    #[test]
    fn check_path_override_requires_unambiguous_component() {
        crate::test_support::with_isolated_home(|home| {
            let component = tempfile::TempDir::new().expect("component");
            write_rig(
                home.path(),
                "multi-component",
                serde_json::json!({
                    "id": "multi-component",
                    "components": {
                        "app": { "path": component.path() },
                        "helper": { "path": component.path() }
                    }
                }),
            );

            let err = match check(
                &test_config_root(),
                "multi-component",
                None,
                Some(&component.path().to_string_lossy()),
            ) {
                Ok(_) => panic!("ambiguous --path should fail"),
                Err(err) => err,
            };

            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("bench.default_component"));
        });
    }

    #[test]
    fn materialize_source_root_follows_package_layout() {
        let package = tempfile::TempDir::new().expect("package");
        let rig_path = package.path().join("rigs/example/rig.json");
        fs::create_dir_all(rig_path.parent().expect("rig directory"))
            .expect("create rig directory");
        fs::create_dir_all(package.path().join("templates")).expect("create templates");
        fs::write(
            package.path().join("templates/base.json"),
            r#"{ "settings": { "inherited": true } }"#,
        )
        .expect("write template");
        fs::write(
            &rig_path,
            r#"{ "extends": "../../templates/base.json", "id": "example" }"#,
        )
        .expect("write rig");

        assert_eq!(
            rig::default_materialize_source_root(&rig_path),
            package.path()
        );
        let (output, exit_code) = show_resolved(&rig_path, None).expect("show --resolved rig");

        assert_eq!(exit_code, 0);
        let output = serde_json::to_value(output).expect("serialize output");
        assert_eq!(
            output["payload"]["rig"],
            serde_json::json!({
                "id": "example",
                "settings": { "inherited": true }
            }),
            "payload.rig remains the existing normalized rig document"
        );
        assert!(output["payload"]["materialized_rig_json_sha256"]
            .as_str()
            .is_some_and(|digest| digest.starts_with("sha256:")));
        assert_eq!(
            rig::default_materialize_source_root(std::path::Path::new("custom/rig.json")),
            std::path::PathBuf::from("custom"),
            "non-package layouts are bounded by the rig directory"
        );
    }

    #[test]
    fn check_static_runs_package_lint_only_ignoring_requirements() {
        crate::test_support::with_isolated_home(|home| {
            write_rig(
                home.path(),
                "lint-cmd",
                serde_json::json!({
                    "id": "lint-cmd",
                    "requirements": {
                        "filesystem_assertions": [
                            { "kind": "file", "path": "/definitely/missing/lint-cmd/marker.txt" }
                        ]
                    }
                }),
            );

            // Full check fails on the missing requirement file.
            let (_check, check_exit) =
                check(&test_config_root(), "lint-cmd", None, None).expect("rig check runs");
            assert_eq!(check_exit, 1, "missing requirement should fail rig check");

            // The lint command skips requirements entirely and succeeds.
            let (output, exit_code) = check_static(&test_config_root(), "lint-cmd", None, false)
                .expect("rig check --static runs");
            assert_eq!(exit_code, 0);
            let json = serde_json::to_value(output).expect("serialize lint output");
            assert_eq!(json["payload"]["command"], "rig.check.static");
            assert_eq!(json["payload"]["success"], true);
        });
    }

    #[test]
    fn check_static_rejects_id_for_installed_rig_id() {
        crate::test_support::with_isolated_home(|home| {
            write_rig(
                home.path(),
                "lint-id-guard",
                serde_json::json!({ "id": "lint-id-guard" }),
            );

            let err = match check_static(&test_config_root(), "lint-id-guard", Some("alpha"), false)
            {
                Ok(_) => panic!("--id against an installed rig id should fail"),
                Err(err) => err,
            };
            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("local package path"));
        });
    }

    #[test]
    fn check_static_all_runs_package_lint_for_multi_rig_package() {
        let temp = tempfile::TempDir::new().expect("package");
        for id in ["alpha", "beta"] {
            let rig_dir = temp.path().join("rigs").join(id);
            std::fs::create_dir_all(&rig_dir).expect("rig dir");
            std::fs::write(
                rig_dir.join("rig.json"),
                serde_json::json!({ "id": id }).to_string(),
            )
            .expect("write rig");
        }

        let (output, exit_code) = check_static(
            &test_config_root(),
            &temp.path().to_string_lossy(),
            None,
            true,
        )
        .expect("rig check --static --all runs");

        assert_eq!(exit_code, 0);
        let json = serde_json::to_value(output).expect("serialize lint output");
        assert_eq!(json["payload"]["command"], "rig.check.static");
        assert_eq!(json["payload"]["success"], true);
    }

    #[test]
    fn check_static_all_reports_static_package_violations_without_live_evaluation() {
        let temp = tempfile::TempDir::new().expect("package");
        let rig_dir = temp.path().join("rigs").join("static-only");
        fs::create_dir_all(&rig_dir).expect("rig dir");
        fs::write(
            rig_dir.join("rig.json"),
            r#"{
                "id": "static-only",
                "requirements": { "executables": [{ "executable": "does-not-exist" }] },
                "extends": "../../missing-template.json"
            }"#,
        )
        .expect("write rig");
        fs::write(temp.path().join("broken.json"), "{").expect("write invalid JSON");
        fs::write(
            temp.path().join("conflicted.txt"),
            "<<<<<<< ours\nvalue\n=======\nother\n>>>>>>> theirs\n",
        )
        .expect("write conflict");

        let (output, exit_code) = check_static(
            &test_config_root(),
            &temp.path().to_string_lossy(),
            None,
            true,
        )
        .expect("rig check --static returns a static failure report");

        assert_eq!(exit_code, 1);
        let json = serde_json::to_value(output).expect("serialize lint output");
        let steps = json["payload"]["pipeline"]["steps"]
            .as_array()
            .expect("lint steps");
        assert!(steps.iter().any(|step| {
            step["label"] == "rig package has no unresolved conflict markers"
                && step["status"] == "fail"
        }));
        assert!(steps.iter().any(|step| {
            step["label"] == "rig package JSON specs parse" && step["status"] == "fail"
        }));
        assert!(steps.iter().any(|step| {
            step["label"] == "rig package template specs materialize" && step["status"] == "fail"
        }));
        assert!(
            steps.iter().all(|step| step["kind"] == "rig-package-lint"),
            "lint-only must not resolve requirements or execute the check pipeline"
        );
    }

    #[test]
    fn up_dry_run_runner_plan_emits_command_only_runner_exec_steps() {
        crate::test_support::with_isolated_home(|home| {
            runners::create(
                r#"{"id":"homeboy-lab","kind":"local","homeboy_path":"/runner/bin/homeboy-patched"}"#,
                false,
            )
            .expect("runner");
            write_rig(
                home.path(),
                "script-matrix",
                serde_json::json!({
                    "id": "script-matrix",
                    "description": "script matrix",
                    "pipeline": {
                        "up": [
                            {
                                "kind": "command",
                                "command": "./scripts/run-one.sh --axis a",
                                "cwd": "packages/tooling",
                                "env": { "MATRIX_AXIS": "a" },
                                "label": "axis a"
                            },
                            {
                                "kind": "command",
                                "command": "./scripts/run-one.sh --axis b",
                                "label": "axis b"
                            }
                        ]
                    }
                }),
            );

            let (output, exit_code) =
                up_runner_exec_plan(&test_config_root(), "script-matrix", "homeboy-lab")
                    .expect("command-only rig should plan");

            assert_eq!(exit_code, 0);
            let json = serde_json::to_value(output).expect("serialize plan");
            assert_eq!(json["variant"], "up_plan");
            assert_eq!(json["payload"]["portable"], true);
            assert_eq!(
                json["payload"]["selected_homeboy_binary"],
                "/runner/bin/homeboy-patched"
            );
            assert_eq!(json["payload"]["steps"].as_array().unwrap().len(), 2);
            assert_eq!(
                json["payload"]["steps"][0]["runner_exec_command"],
                "/runner/bin/homeboy-patched runner exec homeboy-lab --cwd packages/tooling --env MATRIX_AXIS=a -- sh -c './scripts/run-one.sh --axis a'"
            );
            assert_eq!(
                json["payload"]["commands"][1],
                "/runner/bin/homeboy-patched runner exec homeboy-lab -- sh -c './scripts/run-one.sh --axis b'"
            );
        });
    }

    #[test]
    fn up_dry_run_runner_plan_refuses_resource_rigs() {
        crate::test_support::with_isolated_home(|home| {
            runners::create(
                r#"{"id":"homeboy-lab","kind":"local","homeboy_path":"/runner/bin/homeboy-patched"}"#,
                false,
            )
            .expect("runner");
            write_rig(
                home.path(),
                "resource-rig",
                serde_json::json!({
                    "id": "resource-rig",
                    "description": "resource rig",
                    "resources": {
                        "ports": [8888]
                    },
                    "pipeline": {
                        "up": [
                            { "kind": "command", "command": "npm run matrix" }
                        ]
                    }
                }),
            );

            let err = match up_runner_exec_plan(&test_config_root(), "resource-rig", "homeboy-lab")
            {
                Ok(_) => panic!("resource rig should not plan"),
                Err(err) => err,
            };

            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("command-only rigs"));
        });
    }

    fn write_rig(home: &std::path::Path, rig_id: &str, value: serde_json::Value) {
        let dir = home.join(".config/homeboy/rigs");
        fs::create_dir_all(&dir).expect("create rigs dir");
        fs::write(
            dir.join(format!("{rig_id}.json")),
            serde_json::to_string_pretty(&value).expect("serialize rig"),
        )
        .expect("write rig");
    }
}
