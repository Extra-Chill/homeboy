//! Post-materialization dependency hydration for Lab workspaces.
//!
//! After the runner-side workspace is materialized from a filtered snapshot
//! (`vendor/`, `node_modules/`, `target/` are excluded by `default_sync_excludes`),
//! the command starts immediately. Without hydration the offloaded command lands
//! in a workspace with manifests/lockfiles but no installed dependency tree, so
//! workloads that need package dependencies fail before their own checks can run
//! (#7366).
//!
//! Hydration closes that gap by reusing the existing dependency-provider
//! detection in `core::deps` (the machinery behind `homeboy component deps install`) to
//! detect the provider on the controller-side source path — whose
//! manifest/lockfile files travel in the snapshot — and running that provider's
//! install command in the materialized
//! runner workspace root, before the executor starts. No new provider knowledge
//! or framework-specific logic is introduced here; detection stays in `deps.rs`.

use homeboy_core::error::posix_quote_arg;
use serde::{Deserialize, Serialize};

use homeboy_core::deps::{self, HydrationCacheStatus};
use homeboy_core::{Error, Result};

use super::*;

pub(crate) const HYDRATION_SCHEMA: &str = "homeboy/lab-workspace-dependency-hydration/v1";

pub(crate) const HYDRATED: &str = "hydrated";
pub(crate) const SKIPPED_NO_PROVIDER: &str = "skipped_no_provider";
pub(crate) const REUSED_PREPARED_CACHE: &str = "reused_prepared_cache";
pub(crate) const RESTORED_CONTROLLER_CACHE: &str = "restored_controller_cache";
pub(crate) const NOT_APPLIED: &str = "not_applied";
/// Every status a recorded hydration outcome can carry. Durable receipts
/// accept exactly these, so a new outcome cannot be rejected as tampering.
pub(crate) const RECORDED_HYDRATION_STATUSES: [&str; 5] = [
    HYDRATED,
    SKIPPED_NO_PROVIDER,
    REUSED_PREPARED_CACHE,
    RESTORED_CONTROLLER_CACHE,
    NOT_APPLIED,
];

/// Per-provider result of hydrating a materialized runner workspace. Mirrors the
/// shape operators read from `homeboy runner job logs`: the provider that ran,
/// the install command, how long it took, and its exit status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabWorkspaceHydrationStep {
    pub provider_id: String,
    pub command: Vec<String>,
    /// The package root the install ran in, below the workspace root.
    /// Absent on steps recorded before it was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<HydrationCacheStatus>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Number of job events the hydration exec emitted into the runner job
    /// stream (`homeboy runner job logs`).
    pub event_count: usize,
}

/// Aggregate hydration outcome for a single materialized workspace.
#[derive(Debug, Clone, Serialize)]
pub struct LabWorkspaceHydrationOutput {
    pub(crate) schema: &'static str,
    /// `hydrated` when at least one provider install ran, `skipped_no_provider`
    /// when the workspace exposed no detected dependency provider, or
    /// `reused_prepared_cache` when dependencies arrived in a private cached view.
    pub(crate) status: &'static str,
    pub(crate) workspace: String,
    pub(crate) duration_ms: u64,
    pub(crate) steps: Vec<LabWorkspaceHydrationStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cache_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prepared_source_cache_observations: Option<Vec<String>>,
}

impl LabWorkspaceHydrationOutput {
    pub(crate) fn skipped_no_provider(workspace: &str) -> Self {
        Self {
            schema: HYDRATION_SCHEMA,
            status: SKIPPED_NO_PROVIDER,
            workspace: workspace.to_string(),
            duration_ms: 0,
            steps: Vec::new(),
            cache_source: None,
            prepared_source_cache_observations: None,
        }
    }

    fn reused_prepared_cache(workspace: &str) -> Self {
        Self {
            schema: HYDRATION_SCHEMA,
            status: REUSED_PREPARED_CACHE,
            workspace: workspace.to_string(),
            duration_ms: 0,
            steps: Vec::new(),
            cache_source: Some("runner_prepared_source".to_string()),
            prepared_source_cache_observations: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// Detect dependency providers for the controller-side workspace and run each
/// provider's install command in the corresponding materialized runner
/// subdirectory.
///
/// Detection runs against `local_path` (the controller-side source checkout):
/// the manifest/lockfile files are part of the synced snapshot, so they expose
/// the same providers the materialized runner workspace does. Execution runs via
/// the existing runner `exec` path at the provider root below `remote_path`
/// (the materialized workspace root), the same primitive source-CLI dependency
/// bootstrap uses, so
/// the install is recorded as a runner job visible in `runner job logs`.
///
/// A non-zero install exit fails the job before the executor starts with an
/// error classified as workspace setup (distinct from a provider/agent failure).
pub(crate) fn hydrate_lab_workspace_dependencies(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
) -> Result<LabWorkspaceHydrationOutput> {
    hydrate_lab_workspace_dependencies_for_run(runner_id, local_path, remote_path, None)
}

/// Offline-safe dependency setup for `runner exec --sync-workspace`. It uses a
/// runner-owned cache first, then a sealed controller package. It does not
/// install on a miss, but a locked install may replay after a restore.
pub fn hydrate_runner_workspace_dependencies(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
) -> Result<LabWorkspaceHydrationOutput> {
    hydrate_lab_workspace_dependencies_with_policy(
        runner_id,
        local_path,
        remote_path,
        None,
        true,
        None,
        None,
    )
}

const HYDRATION_RUN_SEGMENT: &str = "-lab-hydration-";

pub(crate) fn hydration_execution_run_id(parent_run_id: &str, index: usize) -> String {
    format!("{parent_run_id}{HYDRATION_RUN_SEGMENT}{index}")
}

pub(crate) fn is_hydration_execution_run_id(parent_run_id: &str, candidate: &str) -> bool {
    candidate
        .strip_prefix(parent_run_id)
        .is_some_and(|suffix| suffix.starts_with(HYDRATION_RUN_SEGMENT))
}

/// Hands out hydration child run IDs for one hydration pass. A retry of the
/// same parent hydrates again, so an index already spent by an earlier pass is
/// terminal and cannot be resubmitted; the allocator skips past those.
struct HydrationRunIds<'a> {
    parent_run_id: Option<&'a str>,
    next_index: usize,
}

impl<'a> HydrationRunIds<'a> {
    fn new(parent_run_id: Option<&'a str>) -> Self {
        Self {
            parent_run_id,
            next_index: 0,
        }
    }

    fn next(&mut self) -> Result<Option<String>> {
        let Some(parent_run_id) = self.parent_run_id else {
            return Ok(None);
        };
        let store = homeboy_core::observation::ObservationStore::open_initialized()?;
        loop {
            let run_id = hydration_execution_run_id(parent_run_id, self.next_index);
            self.next_index += 1;
            let terminal = store.get_run(&run_id)?.is_some_and(|run| {
                homeboy_core::observation::RunStatus::from_label(&run.status)
                    .is_some_and(homeboy_core::observation::RunStatus::is_terminal)
            });
            if !terminal {
                return Ok(Some(run_id));
            }
        }
    }
}

fn hydration_runner_exec_options(
    runner_id: &str,
    command: Vec<String>,
    local_path: &Path,
    remote_path: &str,
    run_id: Option<String>,
) -> RunnerExecOptions {
    let mut options = RunnerExecOptions::raw_command(command)
        .with_cwd(remote_path)
        .without_evidence_mirror();
    // Setup commands need the same controller-to-runner mapping as the hot
    // command, including when the daemon rejects a missing package directory.
    let mut source = homeboy_core::source_snapshot::existing_remote(runner_id, remote_path, None);
    source.local_path = Some(local_path.display().to_string());
    options.source_snapshot = Some(source);
    options.run_id = run_id;
    // Hydration children are generic runner executions, not agent-task handoffs.
    options.run_id_owns_generic_exec = options.run_id.is_some();
    options
}

fn hydrate_lab_workspace_dependencies_for_run(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    parent_run_id: Option<&str>,
) -> Result<LabWorkspaceHydrationOutput> {
    hydrate_lab_workspace_dependencies_for_component(
        runner_id,
        local_path,
        remote_path,
        parent_run_id,
        None,
        None,
    )
}

/// `scopes` are the directories the workload's declared gates operate in;
/// only the provider installs they need run. `None` keeps every install.
pub(crate) fn hydrate_lab_workspace_dependencies_for_component(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    parent_run_id: Option<&str>,
    component_id: Option<&str>,
    scopes: Option<&[deps::DependencyScope]>,
) -> Result<LabWorkspaceHydrationOutput> {
    hydrate_lab_workspace_dependencies_with_policy(
        runner_id,
        local_path,
        remote_path,
        parent_run_id,
        false,
        component_id,
        scopes,
    )
}

fn hydrate_lab_workspace_dependencies_with_policy(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    parent_run_id: Option<&str>,
    offline_only: bool,
    component_id: Option<&str>,
    scopes: Option<&[deps::DependencyScope]>,
) -> Result<LabWorkspaceHydrationOutput> {
    let _timing = parent_run_id.and_then(|run_id| {
        match homeboy_core::observation::ObservationStore::open_initialized() {
            Ok(store) => Some(homeboy_core::observation::phase_context::for_run(
                &store, run_id,
            )),
            Err(error) => {
                homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
                None
            }
        }
    });
    let started = std::time::Instant::now();
    let result = homeboy_engine_primitives::phase_timing::PhaseTimer::current().time_with_outcome(
        "stage.lab.dependency_hydration",
        || {
            hydrate_workspace(
                runner_id,
                local_path,
                remote_path,
                parent_run_id,
                offline_only,
                component_id,
                scopes,
            )
        },
        |_| false,
    );
    result.map(|mut output| {
        output.duration_ms = started.elapsed().as_millis() as u64;
        output
    })
}

fn hydrate_workspace(
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    parent_run_id: Option<&str>,
    offline_only: bool,
    component_id: Option<&str>,
    scopes: Option<&[deps::DependencyScope]>,
) -> Result<LabWorkspaceHydrationOutput> {
    let plan = deps::select_dependency_install_steps_for_scopes(
        deps::dependency_install_plan_for_component(
            std::path::Path::new(local_path),
            component_id,
        )?,
        scopes,
    );
    if plan.is_empty() {
        return Ok(LabWorkspaceHydrationOutput::skipped_no_provider(
            remote_path,
        ));
    }
    // Probe only once there is install work the cache could actually replace.
    // Asking first cost a remote round trip on every dependency-free workspace
    // and — because the probe is a raw exec — made hydration fail outright on
    // any runner not explicitly trusted with `allow_raw_exec`, even though
    // those workspaces never needed to reach the runner at all.
    if prepared_source_view_is_ready(runner_id, remote_path, &plan)? {
        let mut output = LabWorkspaceHydrationOutput::reused_prepared_cache(remote_path);
        for step in &plan {
            output.steps.push(LabWorkspaceHydrationStep {
                provider_id: step.provider_id.clone(),
                command: step.invocation.display_argv(),
                package_root: Some(dependency_root(remote_path, step)?),
                cache: Some(HydrationCacheStatus::Hit),
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                job_id: None,
                event_count: 0,
            });
        }
        return Ok(output);
    }
    let runner = crate::load(runner_id)?;
    let source_root = deps::dependency_install_workspace_root(Path::new(local_path))?;
    let mut run_ids = HydrationRunIds::new(parent_run_id);
    if offline_only {
        let mut remaining = plan.as_slice();
        while let Some((step, rest)) = remaining.split_first() {
            let cwd = dependency_root(remote_path, step)?;
            let command = runner_hydration_command(&step.invocation)?;
            let Some(argv) = cache_command(&runner, step, &command, true)? else {
                break;
            };
            let local_cwd = deps::dependency_install_step_workspace_root(&source_root, step)?;
            let options =
                hydration_runner_exec_options(runner_id, argv, &local_cwd, &cwd, run_ids.next()?);
            let (output, exit_code) = exec_hydration(runner_id, options)?;
            if exit_code != 0 {
                if output.stdout.lines().any(|line| line == CACHE_HIT_MARKER) {
                    return Err(hydration_failure_error(
                        remote_path,
                        &LabWorkspaceHydrationStep {
                            provider_id: step.provider_id.clone(),
                            command: step.invocation.display_argv(),
                            package_root: Some(cwd),
                            cache: Some(HydrationCacheStatus::Hit),
                            exit_code,
                            stdout: output.stdout,
                            stderr: output.stderr,
                            job_id: output.job_id,
                            event_count: output.job_events.map_or(0, |events| events.len()),
                        },
                    ));
                }
                break;
            }
            remaining = rest;
        }
        if remaining.is_empty() {
            return Ok(LabWorkspaceHydrationOutput {
                cache_source: Some("runner_lockfile_cache".to_string()),
                ..LabWorkspaceHydrationOutput::reused_prepared_cache(remote_path)
            });
        }
        // Resolved inside the offline branch only: online hydration never
        // touches the controller package cache. Do not overwrite or replay
        // roots already restored by the runner cache.
        if let Some(package) = super::dependency_package::prepare_in_roots(
            homeboy_core::paths::PathRoots::from_environment()?.data(),
            &source_root,
            remaining,
        )? {
            restore_controller_dependency_package(runner_id, remote_path, &package, remaining)?;
            return Ok(LabWorkspaceHydrationOutput {
                schema: HYDRATION_SCHEMA,
                status: RESTORED_CONTROLLER_CACHE,
                workspace: remote_path.to_string(),
                duration_ms: 0,
                steps: Vec::new(),
                cache_source: Some("controller_package".to_string()),
                prepared_source_cache_observations: None,
            });
        }
    }
    if offline_only {
        return Err(Error::validation_invalid_argument(
            "workspace_setup",
            "offline dependency setup has no safe package for this workspace identity",
            Some(remote_path.to_string()),
            Some(vec![
                "Build dependencies on the controller so Homeboy can seal a bounded cache package, or use a runner with a matching prepared cache.".to_string(),
                "The workload was not started; offline setup does not install on a cache miss.".to_string(),
            ]),
        ));
    }

    let mut steps = Vec::new();
    let mut cache_hits = 0;
    for plan_step in &plan {
        let command = runner_hydration_command(&plan_step.invocation)?;
        let component_root = dependency_root(remote_path, plan_step)?;
        let package_root = deps::dependency_install_step_workspace_root(&source_root, plan_step)?;
        if let deps::DependencyInstallInvocation::Argv { argv } = &plan_step.invocation {
            if let Some(check) = deps::PackageManagerVersionCheck::for_install(argv, &package_root)
            {
                check_runner_package_manager_version(
                    runner_id,
                    &package_root,
                    &component_root,
                    &plan_step.provider_id,
                    &check,
                )?;
            }
        }
        let wrapped = cache_command(&runner, plan_step, &command, false)?;
        let is_wrapped = wrapped.is_some();
        let options = hydration_runner_exec_options(
            runner_id,
            wrapped.unwrap_or(command),
            &package_root,
            &component_root,
            run_ids.next()?,
        );
        let (output, exit_code) = exec_hydration(runner_id, options)?;
        let cache = if is_wrapped && output.stdout.lines().any(|line| line == CACHE_HIT_MARKER) {
            cache_hits += 1;
            HydrationCacheStatus::Hit
        } else if is_wrapped && output.stdout.lines().any(|line| line == CACHE_MISS_MARKER) {
            HydrationCacheStatus::Miss
        } else {
            HydrationCacheStatus::Bypassed
        };
        let step = LabWorkspaceHydrationStep {
            provider_id: plan_step.provider_id.clone(),
            command: plan_step.invocation.display_argv(),
            package_root: Some(component_root),
            cache: Some(cache),
            exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            job_id: output.job_id.clone(),
            event_count: output.job_events.map(|events| events.len()).unwrap_or(0),
        };
        if exit_code != 0 {
            return Err(hydration_failure_error(remote_path, &step));
        }
        steps.push(step);
    }
    if !declared_outputs_are_ready(runner_id, remote_path, &plan)? {
        return Err(Error::validation_invalid_argument(
            "workspace_setup",
            "dependency hydration completed without producing its declared outputs",
            Some(remote_path.to_string()),
            None,
        ));
    }

    Ok(LabWorkspaceHydrationOutput {
        schema: HYDRATION_SCHEMA,
        status: if cache_hits == steps.len() {
            REUSED_PREPARED_CACHE
        } else {
            HYDRATED
        },
        workspace: remote_path.to_string(),
        steps,
        cache_source: (cache_hits > 0).then(|| "runner_lockfile_cache".to_string()),
        duration_ms: 0,
        prepared_source_cache_observations: None,
    })
}

const CACHE_MISS_MARKER: &str = "homeboy_dependency_cache event=miss";
const CACHE_HIT_MARKER: &str = "homeboy_dependency_cache event=hit";

const CACHE_OUTPUT_PATHS: &str = r#"case "$operation" in
    absent) for path do
        safe_output_parent "$path" || return 1
        [ ! -L "$path" ] || return 1
        if [ -e "$path" ]; then rmdir -- "$path" 2>/dev/null || return 1; fi
    done ;;
    move) for path do
        if [ -e "$stage/$path" ]; then
            mkdir -p -- "${path%/*}" && mv -- "$stage/$path" "$path" || return 1
        fi
    done ;;
    pack)
        count=$#
        while [ "$count" -gt 0 ]; do
            path=$1; shift; count=$((count - 1))
            safe_output_parent "$path" && [ ! -L "$path" ] || return 1
            if [ -e "$path" ]; then set -- "$@" "$path"; fi
        done
        tar -cf "$tmp" -- "$@" ;;
esac"#;

fn cache_command(
    runner: &crate::Runner,
    step: &deps::DependencyInstallPlanStep,
    command: &[String],
    offline: bool,
) -> Result<Option<Vec<String>>> {
    let Some(root) = runner.workspace_root.as_deref() else {
        return Ok(None);
    };
    let download_env = step.download_cache_env.as_deref().filter(|env| {
        !env.is_empty()
            && env
                .bytes()
                .enumerate()
                .all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit()))
    });
    if offline && !step.allows_output_copy() {
        return Ok(None);
    }
    let cacheable = !step.cache_key_files.is_empty() && !step.outputs.is_empty();
    if !(cacheable || !offline && download_env.is_some()) {
        return Ok(None);
    }
    let root = format!("{}/_dependency_cache", root.trim_end_matches('/'));
    let provider = homeboy_engine_primitives::content_hash::sha256_hex(step.provider_id.as_bytes());
    let mut script = format!(
        "mode={}; cache={}; download_env={}; download_dir={}; hit_marker={}; miss_marker={}; ttl_minutes=10080; identity=;\n",
        if offline { "offline" } else { "online" },
        posix_quote_arg(&format!("{root}/hydration-v2")),
        posix_quote_arg(if offline { "" } else { download_env.unwrap_or_default() }),
        posix_quote_arg(&format!("{root}/downloads/{provider}")),
        posix_quote_arg(CACHE_HIT_MARKER),
        posix_quote_arg(CACHE_MISS_MARKER),
    );
    if cacheable {
        use std::fmt::Write as _;
        let identity = serde_json::to_vec(step)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let identity = homeboy_engine_primitives::content_hash::sha256_hex(&identity);
        // Use the actual runner's runtime as well as the package manager version.
        // The WordPress extension only declares cache inputs for its standalone Composer install.
        let tool = posix_quote_arg(match step.provider_id.as_str() {
            "wordpress" => "composer",
            provider => provider,
        });
        let (runtime, config) = match step.provider_id.as_str() {
            "npm" | "pnpm" | "yarn" => (
                "node -p 'JSON.stringify(process.versions)'",
                "./.npmrc ./.pnpmfile.cjs ./.yarnrc ./.yarnrc.yml",
            ),
            "composer" | "wordpress" => ("php --version", ""),
            _ => ("true", ""),
        };
        let extension_file = match &step.invocation {
            deps::DependencyInstallInvocation::ExtensionEntrypoint {
                extension_id,
                entrypoint,
                ..
            } => format!(
                "shasum -a 256 -- \"$HOME/.config/homeboy/extensions/\"{}/{} && ",
                posix_quote_arg(extension_id),
                posix_quote_arg(entrypoint)
            ),
            _ => String::new(),
        };
        let key_files = step
            .cache_key_files
            .iter()
            .map(|path| posix_quote_arg(&format!("./{}", path.display())))
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(script, "identity={identity}; fingerprint() {{ inputs=$({extension_file}command -v {tool} && {tool} --version && uname -sm && {runtime} && shasum -a 256 -- {key_files}) || return 1; for config in {config}; do if [ -f \"$config\" ]; then digest=$(shasum -a 256 -- \"$config\") || return 1; inputs=\"$inputs $digest\"; fi; done; printf '%s\\n' \"$identity\" \"$inputs\" | shasum -a 256 | awk '{{print $1}}'; }}").unwrap();
        let mut here = step.clone();
        here.workspace_relative_root.clear();
        let checks = declared_output_checks(".", &[here])?.join(" && ");
        let mut outputs: Vec<_> = step
            .outputs
            .iter()
            .map(|output| std::path::Path::new(output.path.trim_start_matches("./")))
            .collect();
        outputs.sort_unstable();
        outputs.dedup();
        // If a directory and one of its files were both declared, move only
        // the directory. Nested workspace outputs keep their relative paths.
        let roots = outputs
            .iter()
            .filter(|path| {
                !outputs
                    .iter()
                    .any(|other| path != &other && path.starts_with(other))
            })
            .collect::<Vec<_>>();
        if roots.iter().any(|path| {
            path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
        }) {
            return Ok(None);
        }
        let args = roots
            .iter()
            .map(|path| posix_quote_arg(&format!("./{}", path.display())))
            .collect::<Vec<_>>()
            .join(" ");
        let replay = step.after_restore.as_ref().map(|argv| {
            argv.iter()
                .map(|arg| posix_quote_arg(arg))
                .collect::<Vec<_>>()
                .join(" ")
        });
        writeln!(
            script,
            "after_restore() {{ {}; }}",
            replay.as_deref().unwrap_or(":")
        )
        .unwrap();
        writeln!(script, "outputs_ready() {{ {checks}; }}").unwrap();
        writeln!(
            script,
            "output_paths() {{ set -- {args}; {CACHE_OUTPUT_PATHS}; }}"
        )
        .unwrap();
    }
    script.push_str(include_str!("hydration_cache.sh"));
    Ok(Some(
        [
            vec![
                "sh".into(),
                "-c".into(),
                script,
                "homeboy-dependency-cache".into(),
            ],
            command.to_vec(),
        ]
        .concat(),
    ))
}

fn restore_controller_dependency_package(
    runner_id: &str,
    remote_path: &str,
    package: &super::dependency_package::DependencyPackage,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<()> {
    restore_controller_dependency_package_with_transfer(
        runner_id,
        remote_path,
        package,
        plan,
        |runner, cache_dir, archive| {
            let transfer = crate::RunnerFileTransfer::for_runner(runner)?;
            transfer.ensure_directory(cache_dir)?;
            transfer.upload_file(&package.path.display().to_string(), archive)
        },
    )
}

fn restore_controller_dependency_package_with_transfer(
    runner_id: &str,
    remote_path: &str,
    package: &super::dependency_package::DependencyPackage,
    plan: &[deps::DependencyInstallPlanStep],
    transfer_package: impl FnOnce(&crate::Runner, &str, &str) -> Result<()>,
) -> Result<()> {
    super::dependency_package::verify(&package.path, &package.sha256)?;
    let runner = crate::load(runner_id)?;
    let root = runner.workspace_root.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "workspace_root",
            "runner dependency cache requires workspace_root",
            Some(runner_id.to_string()),
            None,
        )
    })?;
    let cache_dir = format!(
        "{}/_dependency_cache/controller/{}",
        root.trim_end_matches('/'),
        package.key
    );
    let archive = format!("{cache_dir}/package.zip");
    transfer_package(&runner, &cache_dir, &archive)?;
    let mut setup = declared_output_checks(remote_path, plan)?;
    for step in plan {
        if let Some(argv) = &step.after_restore {
            let cwd = dependency_root(remote_path, step)?;
            // Check the locked inputs in the destination before running an install.
            setup.extend(step.cache_key_files.iter().map(|file| {
                format!(
                    "test -f {}",
                    posix_quote_arg(&Path::new(&cwd).join(file).display().to_string())
                )
            }));
            setup.push(format!(
                "(cd {} && {})",
                posix_quote_arg(&cwd),
                homeboy_engine_primitives::shell::quote_args(argv),
            ));
        }
    }
    let setup = setup.join(" && ");
    let verify_and_restore = format!(
        "test \"$(wc -c < {archive})\" -le {max} && test \"$(shasum -a 256 {archive} | awk '{{print $1}}')\" = {sha} && unzip -oq {archive} -d {workspace} && {setup}",
        archive = posix_quote_arg(&archive), max = super::dependency_package::MAX_PACKAGE_BYTES,
        sha = posix_quote_arg(&package.sha256), workspace = posix_quote_arg(remote_path),
    );
    let (_, exit_code) = exec_hydration(
        runner_id,
        RunnerExecOptions::raw_command(vec![
            "sh".to_string(),
            "-c".to_string(),
            verify_and_restore,
        ])
        .with_cwd(remote_path)
        .without_evidence_mirror(),
    )?;
    if exit_code != 0 {
        return Err(Error::validation_invalid_argument(
            "workspace_setup",
            "runner rejected or could not prepare dependencies from the controller dependency package",
            Some(remote_path.to_string()),
            None,
        ));
    }
    Ok(())
}

fn prepared_source_view_is_ready(
    runner_id: &str,
    remote_path: &str,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<bool> {
    let Some(output_tests) = declared_output_checks_for_complete_plan(remote_path, plan)? else {
        return Ok(false);
    };
    let mut checks = vec![format!(
        "test -f {}",
        posix_quote_arg(
            &homeboy_lab_contract::lab::handoff::runner_workspace_prepared_source_marker_path(
                remote_path
            )
        )
    )];
    checks.extend(output_tests);
    remote_checks_succeed(runner_id, remote_path, checks)
}

fn declared_outputs_are_ready(
    runner_id: &str,
    remote_path: &str,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<bool> {
    let checks = declared_output_checks(remote_path, plan)?;
    if checks.is_empty() {
        return Ok(true);
    }
    remote_checks_succeed(runner_id, remote_path, checks)
}

pub(crate) fn declared_output_checks_for_complete_plan(
    remote_path: &str,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<Option<Vec<String>>> {
    if plan.iter().any(|step| step.outputs.is_empty()) {
        return Ok(None);
    }
    Ok(Some(declared_output_checks(remote_path, plan)?))
}

fn declared_output_checks(
    remote_path: &str,
    plan: &[deps::DependencyInstallPlanStep],
) -> Result<Vec<String>> {
    let mut checks = Vec::new();
    for step in plan {
        for output in &step.outputs {
            let path = deps::dependency_install_step_output_path(
                std::path::Path::new(remote_path),
                step,
                output,
            )?
            .display()
            .to_string();
            if output.kind == deps::DependencyInstallOutputKind::OptionalDirectory {
                let quoted = posix_quote_arg(&path);
                checks.push(format!(
                    "test ! -L {quoted} && {{ test ! -e {quoted} || test -d {quoted}; }}"
                ));
                continue;
            }
            let predicate = match output.kind {
                deps::DependencyInstallOutputKind::Path => "-e",
                deps::DependencyInstallOutputKind::File => "-f",
                deps::DependencyInstallOutputKind::Directory => "-d",
                deps::DependencyInstallOutputKind::OptionalDirectory => unreachable!(),
            };
            checks.push(format!("test {predicate} {}", posix_quote_arg(&path)));
            // An existing but empty dependency directory is not evidence of
            // an installed dependency tree (prepared-source snapshots can
            // retain the directory while excluding its contents).
            if output.kind == deps::DependencyInstallOutputKind::Directory {
                checks.push(format!("test -n \"$(ls -A {})\"", posix_quote_arg(&path)));
            }
        }
    }
    Ok(checks)
}

fn dependency_root(remote_path: &str, step: &deps::DependencyInstallPlanStep) -> Result<String> {
    Ok(
        deps::dependency_install_step_workspace_root(std::path::Path::new(remote_path), step)?
            .display()
            .to_string(),
    )
}

fn remote_checks_succeed(runner_id: &str, remote_path: &str, checks: Vec<String>) -> Result<bool> {
    let (_, exit_code) = exec_hydration(
        runner_id,
        RunnerExecOptions::raw_command(vec![
            "sh".to_string(),
            "-c".to_string(),
            checks.join(" && "),
        ])
        .with_cwd(remote_path)
        .without_evidence_mirror(),
    )?;
    Ok(exit_code == 0)
}

fn exec_hydration(
    runner_id: &str,
    options: RunnerExecOptions,
) -> Result<(crate::execution::RunnerExecOutput, i32)> {
    let (output, exit_code) = exec(runner_id, options.for_setup_step("dependency-hydration"))?;
    if let Some(error) = hydration_cancellation_error(output.job.as_ref()) {
        return Err(error);
    }
    if exit_code < 0 || output.is_in_flight() {
        return Err(Error::new(
            ErrorCode::RunnerLabTransportFailure,
            "Lab dependency hydration did not return a command exit status",
            serde_json::json!({"job_id": output.job_id}),
        )
        .with_retryable(true));
    }
    if let Some(guard) = output
        .metrics
        .as_ref()
        .and_then(|metrics| metrics.guard_violation.as_ref())
    {
        return Err(Error::new(
            ErrorCode::ResourceCapacityReserve,
            guard.operator_message(),
            serde_json::json!({"job_id": output.job_id, "guard_violation": guard}),
        )
        .with_retryable(true));
    }
    Ok((output, exit_code))
}

fn check_runner_package_manager_version(
    runner_id: &str,
    local_package_root: &Path,
    package_root: &str,
    provider_id: &str,
    check: &deps::PackageManagerVersionCheck,
) -> Result<()> {
    let command = vec![
        "sh".into(),
        "-c".into(),
        r#"# Yarn can use a project-pinned executable (Corepack or yarnPath).
if [ "$1" = yarn ]; then exec "$1" --version </dev/null; fi
probe_dir=$(mktemp -d) || exit 1
trap 'rmdir -- "$probe_dir"' EXIT
(cd "$probe_dir" && "$1" --version </dev/null)"#
            .into(),
        "homeboy-package-manager-version".into(),
        check.program.clone(),
    ];
    let options =
        hydration_runner_exec_options(runner_id, command, local_package_root, package_root, None);
    let (output, exit_code) = exec_hydration(runner_id, options)?;
    if let Some(mismatch) = check.mismatch(exit_code == 0, &output.stdout, &output.stderr) {
        return Err(Error::new(
            homeboy_core::ErrorCode::DependencyStepFailed,
            format!(
                "Lab workspace dependency hydration failed: provider `{provider_id}` in `{package_root}`: {}",
                mismatch.message(&check.program),
            ),
            serde_json::json!({
                "schema": HYDRATION_SCHEMA,
                "field": "lab_workspace_dependency_hydration",
                "classification": "workspace_setup",
                "workspace": package_root,
                "provider_id": provider_id,
                "program": check.program,
                "version_mismatch": mismatch,
                "job_id": output.job_id,
            }),
        )
        .with_retryable(true));
    }
    Ok(())
}

/// The logical step recorded for operators: the provider argv with an
/// extension entrypoint shown at its runner-local path, without the guard
/// wrapper whose error text reads like a failure even when the step succeeds.
/// Convert the controller-created declaration into runner-owned argv. Extension
/// entrypoints are deliberately resolved by the runner shell from its HOME,
/// never from the controller's absolute extension installation path.
fn runner_hydration_command(invocation: &deps::DependencyInstallInvocation) -> Result<Vec<String>> {
    match invocation {
        deps::DependencyInstallInvocation::Argv { argv } => Ok(argv.clone()),
        deps::DependencyInstallInvocation::ExtensionEntrypoint {
            extension_id,
            entrypoint,
            argv,
            entrypoint_index,
        } => {
            if *entrypoint_index > argv.len() {
                return Err(Error::validation_invalid_argument(
                    "lab_workspace_dependency_hydration",
                    "extension dependency invocation has an invalid entrypoint position",
                    None,
                    None,
                ));
            }
            if std::path::Path::new(entrypoint)
                .components()
                .any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir | std::path::Component::RootDir
                    )
                })
            {
                return Err(Error::validation_invalid_argument(
                    "lab_workspace_dependency_hydration",
                    "extension dependency entrypoint must be a relative path inside its extension",
                    Some(entrypoint.clone()),
                    None,
                ));
            }
            let resolved_argv = argv
                .iter()
                .enumerate()
                .flat_map(|(index, value)| {
                    let mut value = vec![posix_quote_arg(value)];
                    if index == *entrypoint_index {
                        value.insert(0, "\"$entrypoint\"".to_string());
                    }
                    value
                })
                .chain((*entrypoint_index == argv.len()).then(|| "\"$entrypoint\"".to_string()))
                .collect::<Vec<_>>()
                .join(" ");
            let command = format!(
                "extension_root=\"${{HOME}}/.config/homeboy/extensions/\"{}; entrypoint=\"$extension_root\"/{}; if test ! -f \"$entrypoint\"; then printf '%s\\n' {} >&2; exit 127; fi; exec {}",
                posix_quote_arg(extension_id),
                posix_quote_arg(entrypoint),
                posix_quote_arg(&format!(
                    "Lab dependency hydration requires runner-local extension `{extension_id}` entrypoint `{entrypoint}`. Install or refresh that extension on the runner."
                )),
                resolved_argv,
            );
            Ok(vec!["sh".to_string(), "-c".to_string(), command])
        }
    }
}

/// Keep both ends: some providers print the error before a long usage block,
/// while others print the cause last. The marker counts against the budget.
fn bounded_output(text: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    const OMITTED: &str = "\n…\n";
    let text = text.trim();
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text.into();
    };
    let budget = max_chars.saturating_sub(OMITTED.chars().count());
    if budget < 2 {
        return text[..end].into();
    }
    let tail_chars = budget / 3 + usize::from(budget < 3);
    let head_end = text.char_indices().nth(budget - tail_chars).unwrap().0;
    let tail_start = text.char_indices().rev().nth(tail_chars - 1).unwrap().0;
    format!("{}{OMITTED}{}", &text[..head_end], &text[tail_start..]).into()
}

/// A runner cancellation is not a provider exit, even if runner.exec
/// synthesized an exit code to represent the terminal job.
fn hydration_cancellation_error(job: Option<&homeboy_core::api_jobs::Job>) -> Option<Error> {
    use homeboy_core::{api_jobs::JobStatus, ErrorCode};

    let job = job.filter(|job| job.status == JobStatus::Cancelled)?;
    let reason = job
        .stale_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("runner did not report a cancellation reason");
    Some(
        Error::new(
            ErrorCode::RunnerJobCancelled,
            format!(
                "Lab workspace dependency hydration runner job `{}` was cancelled: {reason}",
                job.id
            ),
            serde_json::json!({
                "schema": HYDRATION_SCHEMA,
                "field": "runner_job_cancelled",
                "pre_execution_phase": "lab_workspace_dependency_hydration",
                "job_id": job.id,
                "stale_reason": job.stale_reason,
            }),
        )
        .with_retryable(true),
    )
}

/// Characters of provider output carried in the failure message itself, so
/// the bounded `agent-task status`/`diagnose` message shows why it failed.
const MESSAGE_OUTPUT_CHARS: usize = 300;
const DETAIL_OUTPUT_CHARS: usize = 2_000;

/// Build the pre-executor failure for a hydration step that exited non-zero.
///
/// A real install exit stops the attempt. Keep both streams: a package manager
/// can name the failing package in stdout and print the error in stderr.
pub fn hydration_failure_error(remote_path: &str, step: &LabWorkspaceHydrationStep) -> Error {
    let excerpts = |limit| {
        [("stdout", &step.stdout), ("stderr", &step.stderr)]
            .into_iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(stream, text)| {
                let text = homeboy_core::redaction::redact_string(text);
                format!("{stream}: {}", bounded_output(&text, limit))
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let excerpt = match excerpts(DETAIL_OUTPUT_CHARS) {
        text if text.is_empty() => "The provider install produced no output.".to_string(),
        text => text,
    };
    let cause = excerpts(MESSAGE_OUTPUT_CHARS);
    let cause = if cause.is_empty() {
        "with no output".into()
    } else {
        format!("({cause})")
    };
    let argv = homeboy_core::redaction::redact_argv(&step.command);
    let command = argv.join(" ");
    let mut error = Error::new(
        ErrorCode::DependencyHydrationFailed,
        format!(
            "Lab workspace dependency hydration failed: provider `{}` exited {} {cause} in `{remote_path}`",
            step.provider_id, step.exit_code,
        ),
        serde_json::json!({
            "field": "lab_workspace_dependency_hydration",
            "classification": "workspace_setup",
            "schema": HYDRATION_SCHEMA,
            "pre_execution_phase": "dependency_hydration",
            "workspace": remote_path,
            "package_root": step.package_root,
            "provider_id": step.provider_id,
            "command": argv,
            "exit_code": step.exit_code,
            "cache": step.cache,
            "output_tail": excerpt,
            "job_id": step.job_id,
        }),
    )
    .with_retryable(false);
    for hint in [
        format!("command: {command}"),
        excerpt,
        "Reproduce locally by running the provider install in the source checkout, then retry Lab offload.".to_string(),
        "Pass --skip-deps-hydration only if the workspace is already hydrated or the job does not need installed dependencies.".to_string(),
    ] {
        error = error.with_hint(hint);
    }
    error
}

/// Hydration outcome as recorded by the offload orchestrator. `NotApplied`
/// captures why hydration was skipped (explicit opt-out); `Applied` carries the
/// per-provider results.
#[derive(Debug, Clone, Serialize)]
pub(crate) enum LabWorkspaceHydrationRecord {
    NotApplied { reason: &'static str },
    Applied(LabWorkspaceHydrationOutput),
}

/// Result of the offload hydration step: the updated plan (with a
/// `lab.hydrate_dependencies` step when hydration ran) and the hydration record.
pub(crate) struct LabOffloadDependencyHydration {
    pub(crate) plan: HomeboyPlan,
    pub(crate) record: LabWorkspaceHydrationRecord,
}

/// Hydration plus the runner jobs that ran it, which the controller's staging
/// receipt records.
pub(crate) struct RecordedLabDependencyHydration {
    pub(crate) hydration: LabOffloadDependencyHydration,
    pub(crate) execution_ids: Vec<String>,
}

/// Cook plans hydrate inside the detached provider worktree, not the staged source.
pub(crate) fn cook_owns_dependency_setup(
    args: &[String],
    plan: Option<&homeboy_agents::agent_task_scheduler::AgentTaskPlan>,
) -> bool {
    crate::lab_args::agent_task_subcommand_is(args, &["cook"])
        || plan.is_some_and(|plan| {
            plan.tasks
                .iter()
                .any(|task| task.metadata.get("cook_hydrate_dependencies").is_some())
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn hydrate_for_lab_workspace_exec_with_lifecycle_for_component(
    skip_deps_hydration: bool,
    cook_attempt: bool,
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    plan: HomeboyPlan,
    agent_task_run_id: Option<&str>,
    component_id: Option<&str>,
    review_subdirectory: Option<&Path>,
) -> Result<RecordedLabDependencyHydration> {
    // Cook hydrates its detached provider worktree, where setup writes can
    // be attributed before harvest. Keep the staged source baseline pristine.
    let mut hydration = hydrate_for_lab_workspace_exec_internal(
        skip_deps_hydration || cook_attempt,
        runner_id,
        local_path,
        remote_path,
        plan,
        agent_task_run_id,
        component_id,
        review_subdirectory,
    )?;
    if cook_attempt && !skip_deps_hydration {
        hydration.record = LabWorkspaceHydrationRecord::NotApplied {
            reason: "cook_attempt_workspace_owns_hydration",
        };
    }
    let execution_ids = match &hydration.record {
        LabWorkspaceHydrationRecord::Applied(output) => output
            .steps
            .iter()
            .filter_map(|step| step.job_id.clone())
            .collect(),
        LabWorkspaceHydrationRecord::NotApplied { .. } => Vec::new(),
    };
    Ok(RecordedLabDependencyHydration {
        hydration,
        execution_ids,
    })
}

fn hydrate_for_lab_workspace_exec_internal(
    skip_deps_hydration: bool,
    runner_id: &str,
    local_path: &str,
    remote_path: &str,
    plan: HomeboyPlan,
    agent_task_run_id: Option<&str>,
    component_id: Option<&str>,
    review_subdirectory: Option<&Path>,
) -> Result<LabOffloadDependencyHydration> {
    let mut record = if skip_deps_hydration {
        LabWorkspaceHydrationRecord::NotApplied { reason: "opt_out" }
    } else {
        // A Cook attempt installs only what its declared verify gates need.
        let (discovery_path, scopes) = if let Some(subdirectory) = review_subdirectory {
            // Discover the review target's providers, then exclude any inferred
            // installs outside its scope. Provider cwd is still repo-relative.
            (
                Path::new(local_path).join(subdirectory),
                Some(vec![deps::DependencyScope {
                    relative_dir: subdirectory.to_path_buf(),
                    ..Default::default()
                }]),
            )
        } else {
            let scopes = agent_task_run_id.and_then(|run_id| {
                let root = deps::dependency_install_workspace_root(Path::new(local_path)).ok()?;
                homeboy_agents::agent_task_service::cook_attempt_gate_dependency_scopes(
                    run_id, &root,
                )
            });
            (local_path.into(), scopes)
        };
        LabWorkspaceHydrationRecord::Applied(hydrate_lab_workspace_dependencies_for_component(
            runner_id,
            &discovery_path.to_string_lossy(),
            remote_path,
            agent_task_run_id,
            component_id,
            scopes.as_deref(),
        )?)
    };

    // Persist a source/dependency preparation only after hydration has completed.
    // The next same-commit job receives a private view of this immutable cache.
    if let LabWorkspaceHydrationRecord::Applied(output) = &mut record {
        // A lockfile hit already has a reusable dependency tree. Avoid
        // copying the entire hydrated checkout again for every new commit.
        if output.status != REUSED_PREPARED_CACHE {
            output.prepared_source_cache_observations = Some(
                crate::workspace::save_prepared_source_cache(runner_id, local_path, remote_path)?
                    .observations,
            );
        }
    }

    let plan = match &record {
        LabWorkspaceHydrationRecord::Applied(output) if !output.is_empty() => with_step(
            plan,
            PlanStep::ready("lab.hydrate_dependencies", "lab.hydrate_dependencies")
                .inputs(
                    PlanValues::new()
                        .string("workspace", &output.workspace)
                        .string("status", output.status)
                        .json("steps", &output.steps),
                )
                .build(),
        ),
        _ => plan,
    };

    Ok(LabOffloadDependencyHydration { plan, record })
}

/// Render the hydration record as offload metadata (`lab_metadata["dependency_hydration"]`).
pub(crate) fn dependency_hydration_metadata(
    record: &LabWorkspaceHydrationRecord,
) -> serde_json::Value {
    match record {
        LabWorkspaceHydrationRecord::NotApplied { reason } => serde_json::json!({
            "schema": HYDRATION_SCHEMA,
            "status": NOT_APPLIED,
            "reason": reason,
        }),
        LabWorkspaceHydrationRecord::Applied(output) => serde_json::to_value(output)
            .unwrap_or_else(|_| {
                serde_json::json!({
                    "schema": HYDRATION_SCHEMA,
                    "status": output.status,
                    "workspace": output.workspace,
                })
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_hydration_preserves_the_runner_reason_without_a_provider_exit() {
        let id = uuid::Uuid::new_v4();
        for reason in [
            Some("attached_exec_owner_abandoned: client heartbeat expired"),
            Some("runner daemon restarted"),
            Some("Lab capacity reclaimed"),
            None,
        ] {
            let mut job: homeboy_core::api_jobs::Job = serde_json::from_value(serde_json::json!({
                "id": id, "operation": "runner.exec", "status": "cancelled",
                "created_at_ms": 1, "updated_at_ms": 2, "event_count": 0,
                "stale_reason": reason,
            }))
            .unwrap();
            let error = hydration_cancellation_error(Some(&job)).unwrap();
            assert_eq!(error.code.as_str(), "runner.job_cancelled");
            assert_eq!(error.retryable, Some(true));
            assert_eq!(error.details["job_id"], id.to_string());
            assert_eq!(error.details["stale_reason"], serde_json::json!(reason));
            assert!(error
                .message
                .contains(reason.unwrap_or("did not report a cancellation reason")));
            assert!(!error.message.contains("exited"));
            job.status = homeboy_core::api_jobs::JobStatus::Failed;
            assert!(hydration_cancellation_error(Some(&job)).is_none());
        }
    }

    #[test]
    fn hydration_execution_ids_are_parent_scoped_and_own_generic_runner_exec_lifecycles() {
        let options = hydration_runner_exec_options(
            "lab",
            vec!["fixture-tool".to_string(), "install".to_string()],
            Path::new("/controller/monorepo/plugins/example"),
            "/runner/workspace/plugins/example",
            Some(hydration_execution_run_id("attempt-1", 2)),
        );
        let source = options
            .source_snapshot
            .as_ref()
            .expect("daemon source mapping");
        assert_eq!(
            source.local_path.as_deref(),
            Some("/controller/monorepo/plugins/example")
        );
        assert_eq!(source.remote_path.as_deref(), options.cwd.as_deref());
        let child = options.run_id.expect("parent-scoped hydration run id");

        assert!(is_hydration_execution_run_id("attempt-1", &child));
        assert!(!is_hydration_execution_run_id("attempt-2", &child));
        assert!(!is_hydration_execution_run_id("attempt-1", "attempt-1"));
        assert!(options.run_id_owns_generic_exec);
        assert!(
            !hydration_runner_exec_options(
                "lab",
                vec!["fixture-tool".to_string()],
                Path::new("/controller/workspace"),
                "/runner/workspace",
                None,
            )
            .run_id_owns_generic_exec
        );
    }

    /// Holds a temp bin dir containing a fake executable. The runner exec path
    /// uses a curated `PATH` (`local_runner_command_path`), not the process
    /// `PATH`, so tests must register the runner with `bin_dir` on its own
    /// `env.PATH` (see [`FakeBinGuard::local_runner_spec`]). The process `PATH`
    /// is intentionally NOT mutated so the fake cannot interfere with parallel
    /// tests that spawn subprocesses.
    struct FakeBinGuard {
        _bin: tempfile::TempDir,
    }

    impl FakeBinGuard {
        /// Create `name` as a fake executable in a temp bin dir.
        fn install(name: &str, script: &str) -> Self {
            let bin = tempfile::tempdir().expect("bin tempdir");
            let exe = bin.path().join(name);
            homeboy_test_support::write_executable(&exe, script, 0o755).expect("fake bin");

            Self { _bin: bin }
        }

        fn bin_dir(&self) -> String {
            self._bin.path().display().to_string()
        }

        /// Build a local-runner JSON spec whose `env.PATH` exposes the fake bin
        /// (plus the inherited PATH) so the runner exec path resolves the fake
        /// executable instead of any system binary.
        fn local_runner_spec(&self, id: &str) -> String {
            let path_env = format!(
                "{}:{}",
                self.bin_dir(),
                std::env::var("PATH").unwrap_or_default()
            );
            serde_json::json!({
                "id": id,
                "kind": "local",
                "env": {"PATH": path_env}
            })
            .to_string()
        }
    }

    /// Prepared-source readiness marker in the runner-owned state directory
    /// beside the workspace; removed again on drop.
    struct PreparedSourceMarker {
        state_dir: std::path::PathBuf,
    }

    impl PreparedSourceMarker {
        fn write(workspace: &std::path::Path) -> Self {
            let workspace = workspace.display().to_string();
            let marker = std::path::PathBuf::from(
                homeboy_lab_contract::lab::handoff::runner_workspace_prepared_source_marker_path(
                    &workspace,
                ),
            );
            std::fs::create_dir_all(marker.parent().expect("state dir")).expect("state dir");
            std::fs::write(&marker, "").expect("prepared marker");
            Self {
                state_dir: std::path::PathBuf::from(
                    homeboy_lab_contract::lab::handoff::runner_workspace_state_dir(&workspace),
                ),
            }
        }
    }

    impl Drop for PreparedSourceMarker {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.state_dir);
        }
    }

    fn write_detected_node_adapter(home: &std::path::Path) {
        let root = home.join(".config/homeboy/extensions/dependency-adapters");
        std::fs::create_dir_all(root.join("examples")).expect("adapter directory");
        std::fs::write(
            root.join("index.json"),
            r#"{
                "schema":"homeboy-extension/dependency-adapter-index/v1",
                "manifests":[{"id":"nodejs-package-managers","ecosystem":"nodejs","path":"examples/nodejs.json"}]
            }"#,
        )
        .expect("adapter index");
        std::fs::write(
            root.join("examples/nodejs.json"),
            r#"{
                "schema":"homeboy-extension/dependency-adapter-manifest/v1",
                "id":"nodejs-package-managers",
                "version":1,
                "ecosystem":"nodejs",
                "project_signals":{"root_files":["package.json"]},
                "lockfile_priority":["package-lock.json"],
                "package_managers":[{
                    "id":"npm",
                    "selection":{"priority":1,"files":["package-lock.json"],"default":true},
                    "commands":{"install":{"command":"npm ci","requires_lockfile":true}},
                    "download_cache":{"env":"npm_config_cache"},
                    "outputs":[{"path":"node_modules","kind":"directory"}]
                }]
            }"#,
        )
        .expect("node adapter");
    }

    fn write_detected_composer_adapter(home: &std::path::Path) {
        let root = home.join(".config/homeboy/extensions/dependency-adapters");
        std::fs::create_dir_all(root.join("examples")).expect("adapter directory");
        std::fs::write(
            root.join("index.json"),
            r#"{
                "schema":"homeboy-extension/dependency-adapter-index/v1",
                "manifests":[{"id":"composer-package-manager","ecosystem":"php","path":"examples/composer.json"}]
            }"#,
        )
        .expect("adapter index");
        std::fs::write(
            root.join("examples/composer.json"),
            r#"{
                "schema":"homeboy-extension/dependency-adapter-manifest/v1",
                "id":"composer-package-manager",
                "version":1,
                "ecosystem":"php",
                "project_signals":{"root_files":["composer.json"]},
                "package_managers":[{
                    "id":"composer",
                    "selection":{"priority":1,"default":true},
                    "commands":{"install":{"command":"composer install"}},
                    "outputs":[{"path":"vendor","kind":"directory"},{"path":"vendor/autoload.php","kind":"file"}]
                }]
            }"#,
        )
        .expect("composer adapter");
    }

    #[test]
    fn hydration_failure_bounds_both_ends_of_provider_output() {
        let head = "In PathDownloader.php: Source path ../../packages/autoloader is not found";
        let tail = "Usage: composer install [options]";
        let short = format!(" {head}\n{tail}\n");
        let long = format!("{head}\n{}\n{tail}\n", "dépendance 🦀\n".repeat(200));
        let exact = "🦀".repeat(DETAIL_OUTPUT_CHARS);
        for (stderr, stdout, source, message_truncated, detail_truncated) in [
            (short.as_str(), "", "stderr", false, false),
            (long.as_str(), "", "stderr", true, true),
            (" \n", long.as_str(), "stdout", true, true),
            (exact.as_str(), "", "stderr", true, false),
            ("", "", "stdout", false, false),
        ] {
            let step = LabWorkspaceHydrationStep {
                cache: None,
                provider_id: "composer".to_string(),
                command: vec!["composer".to_string(), "install".to_string()],
                package_root: None,
                exit_code: 1,
                stdout: stdout.to_string(),
                stderr: stderr.to_string(),
                job_id: None,
                event_count: 0,
            };
            let error = hydration_failure_error("/runner/workspace", &step);
            let excerpt = error.details["output_tail"]
                .as_str()
                .expect("output excerpt");
            assert!(error.hints.iter().any(|hint| hint.message == excerpt));
            let original = if source == "stderr" { stderr } else { stdout }.trim();
            if original.is_empty() {
                assert_eq!(excerpt, "The provider install produced no output.");
                assert!(error.message.contains("with no output"));
                continue;
            }
            let prefix = format!("{source}: ");
            let details = excerpt.strip_prefix(&prefix).expect("source label");
            let message = error
                .message
                .split_once(&prefix)
                .unwrap()
                .1
                .strip_suffix(") in `/runner/workspace`")
                .unwrap();
            for (output, bound, truncated) in [
                (details, DETAIL_OUTPUT_CHARS, detail_truncated),
                (message, MESSAGE_OUTPUT_CHARS, message_truncated),
            ] {
                assert!(output.chars().count() <= bound);
                if truncated {
                    let (first, last) = output.split_once("\n…\n").expect("omission marker");
                    assert!(!first.is_empty() && original.starts_with(first));
                    assert!(!last.is_empty() && original.ends_with(last));
                    if original.starts_with(head) {
                        assert!(first.contains(head));
                        assert!(last.contains(tail));
                    }
                } else {
                    assert_eq!(output, original);
                }
            }
        }
    }

    /// #15039: lab hydration stages a shared-repository worktree when Cook has
    /// already recorded the component identity. The bare path stays ambiguous.
    #[test]
    fn hydration_uses_admitted_component_for_nested_worktree() {
        crate::test_support::with_isolated_home(|home| {
            let root = tempfile::tempdir().expect("repository root");
            let primary = root.path().join("blocks-engine");
            let nested = primary.join("php-transformer");
            let worktree = root
                .path()
                .join("blocks-engine@fix-issue-2194-blocks-engine");
            std::fs::create_dir_all(&nested).expect("nested component");
            homeboy_core::test_support::run_git_fixture_command(&primary, &["init", "-q"]);
            homeboy_core::test_support::run_git_fixture_command(
                &primary,
                &["config", "user.email", "test@example.com"],
            );
            homeboy_core::test_support::run_git_fixture_command(
                &primary,
                &["config", "user.name", "Test"],
            );
            homeboy_core::test_support::run_git_fixture_command(
                &primary,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://example.test/org/blocks-engine.git",
                ],
            );
            std::fs::write(primary.join("README.md"), "root\n").expect("readme");
            homeboy_core::test_support::run_git_fixture_command(&primary, &["add", "."]);
            homeboy_core::test_support::run_git_fixture_command(
                &primary,
                &["commit", "-qm", "base"],
            );
            homeboy_core::test_support::run_git_fixture_command(
                &primary,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "fix/issue-2194",
                    worktree.to_str().expect("worktree path"),
                ],
            );
            let registrations = home.path().join(".config/homeboy/components");
            std::fs::create_dir_all(&registrations).expect("registrations");
            for (id, path) in [("blocks-engine", &primary), ("php-transformer", &nested)] {
                std::fs::write(
                    registrations.join(format!("{id}.json")),
                    serde_json::json!({
                        "local_path": path,
                        "remote_url": "https://github.com/example/blocks-engine.git",
                    })
                    .to_string(),
                )
                .expect("register component");
            }

            // A checkout resolves to its most specific registration (#16570):
            // the worktree root is the root component, not the nested package.
            let bare = hydrate_lab_workspace_dependencies_for_component(
                "unused-runner",
                &worktree.display().to_string(),
                "/remote/blocks-engine",
                None,
                None,
                None,
            )
            .expect("bare worktree path resolves to the root component");
            assert_eq!(bare.status, "skipped_no_provider");

            let staged = hydrate_lab_workspace_dependencies_for_component(
                "unused-runner",
                &worktree.display().to_string(),
                "/remote/blocks-engine",
                None,
                Some("blocks-engine"),
                None,
            )
            .expect("admitted --repo identity stages for lab execution");
            assert_eq!(staged.status, "skipped_no_provider");
        });
    }

    #[test]
    fn explicit_skip_is_a_completed_no_op_without_runner_access() {
        let hydration = hydrate_for_lab_workspace_exec_internal(
            true,
            "unreachable-runner",
            "/missing/controller-workspace",
            "/missing/runner-workspace",
            HomeboyPlan::for_description(homeboy_core::plan::PlanKind::LabOffload, "hydration"),
            None,
            None,
            None,
        )
        .expect("skip does not detect or execute dependencies");

        assert!(matches!(
            hydration.record,
            LabWorkspaceHydrationRecord::NotApplied { reason: "opt_out" }
        ));
        assert!(hydration.plan.steps.is_empty());
        let metadata = dependency_hydration_metadata(&hydration.record);
        assert_eq!(metadata["status"], "not_applied");
        assert_eq!(metadata["reason"], "opt_out");
    }

    #[test]
    fn hydration_skips_when_linked_extensions_do_not_provide_dependencies() {
        crate::test_support::with_isolated_home(|home| {
            let extension_dir = home.path().join(".config/homeboy/extensions/fixture");
            std::fs::create_dir_all(&extension_dir).expect("extension directory");
            std::fs::write(
                extension_dir.join("fixture.json"),
                r#"{"name":"Fixture","version":"1.0.0","test":{"extension_script":"test.sh"}}"#,
            )
            .expect("extension manifest");

            let project = tempfile::tempdir().expect("project tempdir");
            std::fs::write(
                project.path().join("homeboy.json"),
                r#"{"id":"fixture","extensions":{"fixture":{}}}"#,
            )
            .expect("component config");
            let remote = tempfile::tempdir().expect("remote workspace");

            let output = hydrate_lab_workspace_dependencies(
                "unused-runner",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect("no applicable dependency provider skips hydration");

            assert_eq!(output.status, "skipped_no_provider");
            assert!(output.steps.is_empty());
        });
    }

    /// End-to-end hydration against a local runner: a declared provider command
    /// runs in the materialized workspace and hydration reports provider id,
    /// command, and exit status.
    #[test]
    fn hydration_runs_detected_provider_install_on_runner() {
        let timing_dir = tempfile::tempdir().unwrap();
        let timing_store = homeboy_core::observation::ObservationStore::open_initialized_at(
            timing_dir.path().join("timing.db"),
        )
        .unwrap();
        let timing_run = timing_store
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing =
            homeboy_core::observation::phase_context::for_run(&timing_store, &timing_run.id);

        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install(
                "fixture-tool",
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > hydration-args.txt\n",
            );
            crate::create(&path_guard.local_runner_spec("lab-local"), false)
                .expect("create local runner");

            let project = tempfile::tempdir().expect("project tempdir");
            let manifest = r#"{"id":"fixture-deps","deps":{
                "provider": "declared-provider",
                "commands": { "install": { "argv": ["fixture-tool", "install", "--no-interaction", "--no-progress"] } }
            }}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest)
                .expect("provider manifest");
            let remote = tempfile::tempdir().expect("remote workspace");
            std::fs::write(remote.path().join("homeboy.json"), manifest)
                .expect("remote provider manifest");

            let output = hydrate_lab_workspace_dependencies(
                "lab-local",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect("hydration succeeds");

            assert_eq!(output.status, "hydrated");
            assert_eq!(output.workspace, remote.path().display().to_string());
            assert_eq!(output.steps.len(), 1);
            let step = &output.steps[0];
            assert_eq!(step.provider_id, "declared-provider");
            assert_eq!(step.exit_code, 0);
            let spans = timing_store.phase_spans(&timing_run.id).unwrap().spans;
            let span = spans
                .iter()
                .find(|span| span.id == "stage.lab.dependency_hydration")
                .expect("persisted phase");
            assert_eq!(
                span.status,
                homeboy_engine_primitives::phase_timing::PhaseStatus::Ok
            );
            assert!(span.duration_ms.is_some());
            assert_eq!(
                step.command,
                vec![
                    "fixture-tool".to_string(),
                    "install".to_string(),
                    "--no-interaction".to_string(),
                    "--no-progress".to_string(),
                ]
            );
            // The fake provider command ran inside the materialized workspace root.
            assert_eq!(
                std::fs::read_to_string(remote.path().join("hydration-args.txt"))
                    .expect("provider command ran"),
                "install\n--no-interaction\n--no-progress\n"
            );
        });
    }

    /// A recovered retry hydrates the same parent again; the earlier pass left
    /// `<parent>-lab-hydration-0` terminal, so each pass needs a fresh child ID.
    #[test]
    fn repeated_hydration_of_one_parent_mints_fresh_child_run_ids() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install("fixture-tool", "#!/bin/sh\nexit 0\n");
            crate::create(&path_guard.local_runner_spec("lab-local"), false)
                .expect("create local runner");
            let project = tempfile::tempdir().expect("project tempdir");
            let manifest = r#"{"id":"fixture-deps","deps":{
                "provider": "declared-provider",
                "commands": { "install": { "argv": ["fixture-tool", "install"] } }
            }}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest).unwrap();
            let path = project.path().display().to_string();
            let parent = "retry-84efe344";
            let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();

            for pass in 0..3 {
                let output = hydrate_lab_workspace_dependencies_for_run(
                    "lab-local",
                    &path,
                    &path,
                    Some(parent),
                )
                .unwrap_or_else(|error| panic!("hydration pass {pass}: {error}"));
                assert_eq!(output.status, "hydrated");
                // This pass used the next unspent child; the runner then
                // settles it terminal, as a finished hydration job does.
                let child = hydration_execution_run_id(parent, pass);
                assert!(store.get_run(&child).unwrap().is_some(), "pass {pass}");
                store
                    .finish_run(&child, homeboy_core::observation::RunStatus::Fail, None)
                    .unwrap();
            }
        });
    }

    #[test]
    fn hydration_checks_package_manager_on_runner_for_selected_steps() {
        crate::test_support::with_isolated_home(|_| {
            let bin = FakeBinGuard::install(
                "pnpm",
                "#!/bin/sh\nif [ \"$1\" = --version ] && [ ! -f package.json ]; then echo 1.2.3; else : > installed; fi\n",
            );
            crate::create(&bin.local_runner_spec("lab-local"), false).unwrap();
            let project = tempfile::tempdir().unwrap();
            std::fs::write(project.path().join("homeboy.json"), r#"{"id":"fixture-deps","deps":{"provider":"pnpm","commands":{"install":{"argv":["pnpm","install"]}}}}"#).unwrap();
            std::fs::write(
                project.path().join("package.json"),
                r#"{"packageManager":"pnpm@12.22.0"}"#,
            )
            .unwrap();
            let path = project.path().to_str().unwrap();
            let scopes = [deps::DependencyScope {
                relative_dir: "composer-package".into(),
                programs: ["composer".to_string()].into_iter().collect(),
            }];
            let skipped = hydrate_lab_workspace_dependencies_for_component(
                "lab-local",
                path,
                path,
                None,
                None,
                Some(&scopes),
            )
            .unwrap();
            assert!(skipped.is_empty());
            let error = hydrate_lab_workspace_dependencies("lab-local", path, path).unwrap_err();
            assert_eq!(error.code, homeboy_core::ErrorCode::DependencyStepFailed);
            assert_eq!(error.details["classification"], "workspace_setup");
            assert!(error.message.contains("pnpm 1.2.3"), "{error}");
            assert!(!project.path().join("installed").exists());
        });
    }

    /// A prepared-source marker is stale while any declared output is missing:
    /// both the dependency directory and the build output must exist to reuse.
    #[test]
    fn prepared_marker_missing_declared_outputs_hydrates() {
        for dependency_dir_present in [false, true] {
            crate::test_support::with_isolated_home(|_| {
                let path_guard = FakeBinGuard::install(
                    "fixture-tool",
                    "#!/bin/sh\nmkdir -p node_modules/example apps/cli/dist/cli\nprintf installed > node_modules/example/index.js\nprintf ready > apps/cli/dist/cli/main.mjs\n",
                );
                crate::create(&path_guard.local_runner_spec("lab-local"), false)
                    .expect("create local runner");
                let project = tempfile::tempdir().expect("project");
                let manifest = r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["fixture-tool","install"]}},"outputs":[{"path":"node_modules","kind":"directory"},{"path":"apps/cli/dist/cli/main.mjs","kind":"file"}]}}"#;
                std::fs::write(project.path().join("homeboy.json"), manifest).expect("manifest");
                let remote = tempfile::tempdir().expect("remote");
                std::fs::write(remote.path().join("homeboy.json"), manifest)
                    .expect("remote manifest");
                let _marker = PreparedSourceMarker::write(remote.path());
                if dependency_dir_present {
                    std::fs::create_dir(remote.path().join("node_modules"))
                        .expect("dependency output");
                }

                let output = hydrate_lab_workspace_dependencies(
                    "lab-local",
                    &project.path().display().to_string(),
                    &remote.path().display().to_string(),
                )
                .expect("stale marker runs hydration");

                assert_eq!(output.status, "hydrated", "{dependency_dir_present}");
                assert!(remote
                    .path()
                    .join("node_modules/example/index.js")
                    .is_file());
                assert!(remote.path().join("apps/cli/dist/cli/main.mjs").is_file());
            });
        }
    }

    /// A missing or empty `node_modules` under a prepared marker triggers the
    /// detected npm install; the validated result is then reused.
    #[test]
    fn detected_npm_hydrates_stale_marker_then_reuses_validated_outputs() {
        for empty_node_modules in [false, true] {
            crate::test_support::with_isolated_home(|home| {
                write_detected_node_adapter(home.path());
                let path_guard = FakeBinGuard::install(
                    "npm",
                    "#!/bin/sh\nmkdir -p node_modules/example\nprintf installed > node_modules/example/index.js\nprintf x >> npm-runs\n",
                );
                crate::create(&path_guard.local_runner_spec("lab-detected-npm"), false)
                    .expect("create local runner");
                let project = tempfile::tempdir().expect("controller project");
                std::fs::write(project.path().join("package.json"), "{}")
                    .expect("package manifest");
                std::fs::write(project.path().join("package-lock.json"), "{}").expect("lockfile");
                let remote = tempfile::tempdir().expect("runner workspace");
                let _marker = PreparedSourceMarker::write(remote.path());
                if empty_node_modules {
                    std::fs::create_dir(remote.path().join("node_modules"))
                        .expect("empty excluded dependency directory");
                }

                let first = hydrate_lab_workspace_dependencies(
                    "lab-detected-npm",
                    &project.path().display().to_string(),
                    &remote.path().display().to_string(),
                )
                .expect("unusable node_modules triggers detected npm hydration");
                assert_eq!(first.status, "hydrated", "{empty_node_modules}");
                assert_eq!(first.steps[0].provider_id, "npm");
                assert_eq!(first.steps[0].command, ["sh", "-c", "npm ci"]);
                assert!(remote
                    .path()
                    .join("node_modules/example/index.js")
                    .is_file());

                let second = hydrate_lab_workspace_dependencies(
                    "lab-detected-npm",
                    &project.path().display().to_string(),
                    &remote.path().display().to_string(),
                )
                .expect("validated node_modules is reusable");
                assert_eq!(second.status, "reused_prepared_cache");
                assert_eq!(
                    std::fs::read_to_string(remote.path().join("npm-runs")).expect("npm run count"),
                    "x"
                );
            });
        }
    }

    #[test]
    fn review_test_stages_repository_and_runs_in_subdirectory() {
        use homeboy_core::test_support::run_git_fixture_command as git;

        crate::test_support::with_isolated_home(|home| {
            write_detected_composer_adapter(home.path());
            let composer = FakeBinGuard::install(
                "composer",
                "#!/bin/sh\nset -eu\ntest -f ../../packages/autoloader/composer.json\nmkdir -p vendor\nprintf autoload > vendor/autoload.php\n",
            );
            let runner_root = tempfile::tempdir().expect("runner workspace root");
            let runner_id = "lab-nested-composer";
            let mut spec: serde_json::Value =
                serde_json::from_str(&composer.local_runner_spec(runner_id)).unwrap();
            spec["workspace_root"] = serde_json::json!(runner_root.path());
            crate::create(&spec.to_string(), false).expect("local runner");

            let repository = tempfile::tempdir().expect("controller repository");
            let root = repository.path().canonicalize().unwrap();
            let scope = "projects/plugins/example";
            let component = root.join(scope);
            let sibling = root.join("projects/packages/autoloader");
            for package in [&root, &component, &sibling] {
                std::fs::create_dir_all(package).unwrap();
                std::fs::write(package.join("composer.json"), "{}").unwrap();
            }
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(
                &root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            );

            let cli = FakeBinGuard::install(
                "homeboy",
                "#!/bin/sh\nset -eu\ntest \"$1 $2 $3\" = 'review test --path'\ntest \"$4\" = \"$(pwd -P)\"\ntest -f ../../packages/autoloader/composer.json\ntest -f vendor/autoload.php\n",
            );
            let args = ["homeboy", "review", "test", "--path", scope].map(str::to_string);
            let request = LabOffloadRequest {
                source_path: Some(&component),
                ..LabOffloadRequest::for_test(&args)
            };
            let contract = homeboy_core::lab_routing::lab_offload_command_from_contract(
                homeboy_core::lab_contract::LabCommandContract::portable(
                    "review test",
                    None,
                    false,
                    &[],
                ),
                Vec::new(),
            );
            let stage = prepare_lab_offload_workspace_stage(
                &request,
                contract,
                base_lab_plan(None),
                runner_id,
                &component,
                &[format!("{}/homeboy", cli.bin_dir())],
                runner_root.path().to_str(),
                None,
                &args,
                None,
            )
            .expect("stage review workspace");
            assert_eq!(Path::new(&stage.synced.local_path), root);
            let scoped_path = stage.review_subdirectory.as_deref();
            let skipped = hydrate_for_lab_workspace_exec_internal(
                true,
                runner_id,
                &stage.synced.local_path,
                &stage.remote_cwd,
                stage.plan.clone(),
                None,
                None,
                scoped_path,
            )
            .expect("skip review dependency hydration");
            assert!(matches!(
                skipped.record,
                LabWorkspaceHydrationRecord::NotApplied { reason: "opt_out" }
            ));
            let cwd = workspace_command_cwd(&stage.remote_cwd, scoped_path);
            assert!(!Path::new(&cwd).join("vendor").exists());
            let hydration = hydrate_for_lab_workspace_exec_internal(
                false,
                runner_id,
                &stage.synced.local_path,
                &stage.remote_cwd,
                stage.plan,
                None,
                None,
                scoped_path,
            )
            .expect("only the review target's Composer install should run");
            let LabWorkspaceHydrationRecord::Applied(output) = hydration.record else {
                panic!("expected hydration");
            };
            assert_eq!(output.steps.len(), 1);
            assert_eq!(output.steps[0].package_root.as_deref(), Some(cwd.as_str()));
            let (output, code) = crate::exec(
                runner_id,
                RunnerExecOptions::raw_command(stage.command)
                    .with_cwd(&cwd)
                    .without_evidence_mirror(),
            )
            .expect("run staged review command");
            assert_eq!(code, 0, "{}", output.stderr);
        });
    }

    #[test]
    fn successful_live_hydration_requires_declared_output_kind() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install(
                "fixture-tool",
                "#!/bin/sh\nprintf not-a-directory > node_modules\n",
            );
            crate::create(
                &path_guard.local_runner_spec("lab-wrong-output-kind"),
                false,
            )
            .expect("create local runner");
            let project = tempfile::tempdir().expect("project");
            let manifest = r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["fixture-tool","install"]}},"outputs":[{"path":"node_modules","kind":"directory"}]}}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest).expect("manifest");
            let remote = tempfile::tempdir().expect("remote");

            let error = hydrate_lab_workspace_dependencies(
                "lab-wrong-output-kind",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect_err("a zero exit without the declared directory must fail");

            assert_eq!(error.code, ErrorCode::ValidationInvalidArgument);
            assert!(error.message.contains("declared outputs"));
        });
    }

    #[test]
    fn prepared_marker_cannot_reuse_an_outputless_provider_plan() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install(
                "fixture-tool",
                "#!/bin/sh\nprintf hydrated > hydration-ran\n",
            );
            crate::create(&path_guard.local_runner_spec("lab-outputless"), false)
                .expect("create local runner");
            let project = tempfile::tempdir().expect("project");
            let manifest = r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["fixture-tool","install"]}}}}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest).expect("manifest");
            let remote = tempfile::tempdir().expect("remote");
            std::fs::write(remote.path().join("homeboy.json"), manifest).expect("remote manifest");
            let _marker = PreparedSourceMarker::write(remote.path());

            let output = hydrate_lab_workspace_dependencies(
                "lab-outputless",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect("outputless plan hydrates instead of reusing marker");

            assert_eq!(output.status, "hydrated");
            assert!(remote.path().join("hydration-ran").is_file());
        });
    }

    #[test]
    fn prepared_marker_with_declared_outputs_reuses_cache() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install("fixture-tool", "#!/bin/sh\nexit 99\n");
            crate::create(&path_guard.local_runner_spec("lab-local"), false)
                .expect("create local runner");
            let project = tempfile::tempdir().expect("project");
            let manifest = r#"{"id":"fixture-deps","deps":{"provider":"fixture","commands":{"install":{"argv":["fixture-tool","install"]}},"outputs":[{"path":"node_modules","kind":"directory"},{"path":"apps/cli/dist/cli/main.mjs","kind":"file"}]}}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest).expect("manifest");
            let remote = tempfile::tempdir().expect("remote");
            std::fs::write(remote.path().join("homeboy.json"), manifest).expect("remote manifest");
            let _marker = PreparedSourceMarker::write(remote.path());
            std::fs::create_dir_all(remote.path().join("node_modules/example"))
                .expect("dependency output");
            std::fs::write(
                remote.path().join("node_modules/example/index.js"),
                "installed",
            )
            .expect("installed dependency");
            std::fs::create_dir_all(remote.path().join("apps/cli/dist/cli"))
                .expect("build directory");
            std::fs::write(remote.path().join("apps/cli/dist/cli/main.mjs"), "ready")
                .expect("build output");

            let output = hydrate_lab_workspace_dependencies(
                "lab-local",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect("validated cache avoids install");

            assert_eq!(output.status, "reused_prepared_cache");
            assert!(!remote.path().join(".homeboy").exists());
        });
    }

    #[test]
    fn detected_controller_dependencies_restore_through_restore_path() {
        crate::test_support::with_isolated_home(|home| {
            write_detected_node_adapter(home.path());
            let project = tempfile::tempdir().expect("controller project");
            std::fs::write(project.path().join("package.json"), "{}").expect("package manifest");
            std::fs::write(project.path().join("package-lock.json"), "{}").expect("lockfile");
            std::fs::create_dir_all(project.path().join("node_modules/tar")).expect("dependencies");
            std::fs::write(
                project.path().join("node_modules/tar/index.js"),
                "module.exports = {};",
            )
            .expect("dependency file");

            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                let cli = project.path().join("node_modules/@fixture/tool/bin/cli");
                std::fs::create_dir_all(cli.parent().expect("CLI directory"))
                    .expect("scoped package");
                homeboy_test_support::write_executable(
                    &cli,
                    "#!/bin/sh\nprintf 'hydrated-cli\\n'\n",
                    0o755,
                )
                .expect("installed CLI");

                let bins = project.path().join("node_modules/.bin");
                std::fs::create_dir(&bins).expect("npm executable links");
                symlink("../@fixture/tool/bin/cli", bins.join("fixture-tool"))
                    .expect("npm bin link");
            }

            let remote = tempfile::tempdir().expect("restored workspace");
            let runner_root = tempfile::tempdir().expect("runner root");
            crate::create(
                &serde_json::json!({
                    "id": "lab-offline-restore",
                    "kind": "local",
                    "workspace_root": runner_root.path()
                })
                .to_string(),
                false,
            )
            .expect("create local runner");
            let plan = deps::dependency_install_plan(project.path()).expect("detected npm plan");
            let data_root = tempfile::tempdir().expect("package data root");
            let package = super::super::dependency_package::prepare_in_roots(
                data_root.path(),
                project.path(),
                &plan,
            )
            .expect("seal dependencies")
            .expect("declared dependencies are packageable");

            restore_controller_dependency_package_with_transfer(
                "lab-offline-restore",
                &remote.path().display().to_string(),
                &package,
                &plan,
                |_, cache_dir, archive| {
                    std::fs::create_dir_all(cache_dir).map_err(|error| {
                        Error::internal_io(error.to_string(), Some(cache_dir.to_string()))
                    })?;
                    std::fs::copy(&package.path, archive).map_err(|error| {
                        Error::internal_io(error.to_string(), Some(archive.to_string()))
                    })?;
                    Ok(())
                },
            )
            .expect("restore path installs the controller package");

            assert_eq!(
                std::fs::read_to_string(remote.path().join("node_modules/tar/index.js"))
                    .expect("restored dependency"),
                "module.exports = {};"
            );
            #[cfg(unix)]
            {
                let restored = remote.path().join("node_modules/.bin/fixture-tool");
                assert_eq!(
                    std::fs::read_link(&restored).expect("restored link"),
                    std::path::PathBuf::from("../@fixture/tool/bin/cli")
                );
                let output = std::process::Command::new(restored)
                    .output()
                    .expect("run hydrated CLI");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(output.stdout, b"hydrated-cli\n");
            }
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn hydration_replays_locked_install_after_runner_cache_and_dependency_package_restore() {
        use std::fs;

        crate::test_support::with_isolated_home(|_| {
            let bin = FakeBinGuard::install(
                "composer",
                r#"#!/bin/sh
set -eu
if [ "$*" = --version ]; then echo 'Composer version 2.8.0'; exit 0; fi
test "$*" = install
test -f composer.lock
if [ -f vendor/autoload.php ]; then
    echo replay >> invocations
    test ! -f fail-replay || exit 7
else
    echo install >> invocations
    mkdir -p vendor
    touch vendor/autoload.php
fi
pwd -P > vendor/metadata
"#,
            );
            homeboy_test_support::write_executable(
                bin._bin.path().join("php"),
                "#!/bin/sh\necho PHP 8.4\n",
                0o755,
            )
            .unwrap();
            let family = tempfile::tempdir().unwrap();
            let runner_id = "composer-restore";
            let mut spec: serde_json::Value =
                serde_json::from_str(&bin.local_runner_spec(runner_id)).unwrap();
            spec["workspace_root"] = serde_json::json!(family.path());
            crate::create(&spec.to_string(), false).unwrap();
            let workspace = || {
                let work = tempfile::tempdir_in(family.path()).unwrap();
                let root = work.path().join("nested");
                fs::create_dir(&root).unwrap();
                fs::write(
                    root.join("composer.json"),
                    r#"{"require":{"fixture/dep":"1.0.0"}}"#,
                )
                .unwrap();
                fs::write(root.join("composer.lock"), r#"{"packages":[]}"#).unwrap();
                (work, root)
            };
            let (source, source_root) = workspace();
            let adapter: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../../extensions/dependency-adapters/examples/composer.json"
            ))
            .unwrap();
            // Git makes the install root relative to the staged workspace, not the component.
            homeboy_core::test_support::run_git_fixture_command(source.path(), &["init"]);
            fs::write(
                source_root.join("homeboy.json"),
                serde_json::json!({"id": "fixture", "deps": adapter}).to_string(),
            )
            .unwrap();
            let hydrate = |remote: &Path| {
                hydrate_lab_workspace_dependencies(
                    runner_id,
                    source_root.to_str().unwrap(),
                    remote.to_str().unwrap(),
                )
            };
            let assert_replayed = |root: &Path| {
                assert_eq!(
                    fs::read_to_string(root.join("invocations")).unwrap(),
                    "replay\n"
                );
                assert_eq!(
                    fs::read_to_string(root.join("vendor/metadata"))
                        .unwrap()
                        .trim(),
                    root.canonicalize().unwrap().to_str().unwrap()
                );
            };

            assert_eq!(
                hydrate(source.path()).unwrap().steps[0].cache,
                Some(HydrationCacheStatus::Miss)
            );
            let (warm, warm_root) = workspace();
            assert_eq!(
                hydrate(warm.path()).unwrap().steps[0].cache,
                Some(HydrationCacheStatus::Hit)
            );
            assert_replayed(&warm_root);
            let (failed, failed_root) = workspace();
            fs::write(failed_root.join("fail-replay"), "").unwrap();
            assert!(hydrate_runner_workspace_dependencies(
                runner_id,
                source_root.to_str().unwrap(),
                failed.path().to_str().unwrap()
            )
            .is_err());
            assert_eq!(
                fs::read_to_string(failed_root.join("invocations")).unwrap(),
                "replay\n"
            );

            let plan = deps::dependency_install_plan(&source_root).unwrap();
            let package = super::super::dependency_package::prepare_in_roots(
                family.path(),
                source.path(),
                &plan,
            )
            .unwrap()
            .expect("locked Composer outputs can be packaged");
            let (remote, remote_root) = workspace();
            restore_controller_dependency_package_with_transfer(
                runner_id,
                remote.path().to_str().unwrap(),
                &package,
                &plan,
                |_, cache_dir, archive| {
                    fs::create_dir_all(cache_dir).unwrap();
                    fs::copy(&package.path, archive).unwrap();
                    Ok(())
                },
            )
            .unwrap();
            assert_replayed(&remote_root);
        });
    }

    /// Cold and warm Lab hydration run in fresh workspaces, and offline
    /// hydration can consume the same archive without starting an install.
    #[test]
    #[cfg(target_os = "linux")]
    fn public_runner_hydration_reuses_lockfile_and_toolchain_cache() {
        crate::test_support::with_isolated_home(|home| {
            write_detected_node_adapter(home.path());
            let bin = FakeBinGuard::install("npm", "#!/bin/sh\nif test \"$1\" = --version; then echo toolchain-v1; else mkdir -p node_modules; printf installed > node_modules/dependency; printf x >> \"$npm_config_cache/installs\"; fi\n");
            homeboy_test_support::write_executable(
                &bin._bin.path().join("node"),
                "#!/bin/sh\necho node-fixture\n",
                0o755,
            )
            .unwrap();
            let family = tempfile::tempdir().expect("workspace family");
            let mut spec: serde_json::Value =
                serde_json::from_str(&bin.local_runner_spec("cache-runner")).unwrap();
            spec["workspace_root"] = serde_json::json!(family.path());
            crate::create(&spec.to_string(), false).expect("runner");
            let source = tempfile::tempdir().expect("source");
            std::fs::write(source.path().join("package.json"), "{}").unwrap();
            std::fs::write(source.path().join("package-lock.json"), "lock-v1").unwrap();
            std::fs::create_dir(source.path().join("node_modules")).unwrap();
            std::fs::write(source.path().join("node_modules/dependency"), "installed").unwrap();
            let hydrate = |online: bool| {
                let workspace = tempfile::tempdir_in(family.path()).unwrap();
                for name in ["package.json", "package-lock.json"] {
                    std::fs::copy(source.path().join(name), workspace.path().join(name)).unwrap();
                }
                let hydrate = if online {
                    hydrate_lab_workspace_dependencies
                } else {
                    hydrate_runner_workspace_dependencies
                };
                let output = hydrate(
                    "cache-runner",
                    source.path().to_str().unwrap(),
                    workspace.path().to_str().unwrap(),
                )
                .expect("public hydration");
                assert_eq!(
                    std::fs::read_to_string(workspace.path().join("node_modules/dependency"))
                        .unwrap(),
                    "installed"
                );
                serde_json::to_value(output).unwrap()
            };
            let cold = hydrate(true);
            let warm = hydrate(true);
            assert_eq!(cold["status"], HYDRATED);
            assert_eq!(cold["steps"][0]["cache"], "miss");
            assert_eq!(warm["steps"][0]["cache"], "hit");
            assert_eq!(warm["steps"][0]["provider_id"], "npm");
            assert_eq!(warm["cache_source"], "runner_lockfile_cache");
            assert!(cold["duration_ms"].is_u64() && warm["duration_ms"].is_u64());
            eprintln!(
                "stage.lab.dependency_hydration: cold={} ms, warm={} ms",
                cold["duration_ms"], warm["duration_ms"]
            );
            let hit = hydrate(false);
            assert_eq!(hit["status"], REUSED_PREPARED_CACHE);
            assert_eq!(hit["cache_source"], "runner_lockfile_cache");
            assert_eq!(hit["steps"], serde_json::json!([]));
            std::fs::write(source.path().join("package-lock.json"), "lock-v2").unwrap();
            let pair = std::thread::scope(|scope| {
                let other = scope.spawn(|| hydrate(true));
                [hydrate(true), other.join().unwrap()]
            });
            assert_eq!(
                pair.iter()
                    .filter(|output| output["status"] == HYDRATED)
                    .count(),
                1
            );
            assert_eq!(
                pair.iter()
                    .filter(|output| output["cache_source"] == "runner_lockfile_cache")
                    .count(),
                1
            );
            assert_eq!(hydrate(false)["cache_source"], "runner_lockfile_cache");
            let downloads = family.path().join("_dependency_cache/downloads");
            let npm_cache = std::fs::read_dir(downloads)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(
                std::fs::read_to_string(npm_cache.join("installs")).unwrap(),
                "xx"
            );
            homeboy_test_support::write_executable(
                &bin._bin.path().join("npm"),
                "#!/bin/sh\nif test \"$1\" = --version; then echo toolchain-v2; else mkdir -p node_modules; printf installed > node_modules/dependency; fi\n",
                0o755,
            )
            .unwrap();
            assert_eq!(hydrate(true)["status"], HYDRATED);
            assert_eq!(hydrate(false)["cache_source"], "runner_lockfile_cache");

            let cache = family.path().join("_dependency_cache/hydration-v2");
            let archive_count = || {
                std::fs::read_dir(&cache)
                    .unwrap()
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .flat_map(|bucket| std::fs::read_dir(bucket.path()).unwrap().flatten())
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tar"))
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            };
            let old_archives = archive_count();
            assert_eq!(old_archives.len(), 3);
            for path in old_archives
                .iter()
                .chain(std::iter::once(&cache.join(".sweep")))
            {
                let expired =
                    std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86400);
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(expired)
                    .unwrap();
            }
            assert_eq!(hydrate(true)["status"], HYDRATED);
            assert_eq!(archive_count().len(), 1);
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn yarn_berry_workspace_restores_member_outputs_and_rekeys_on_manifest_changes() {
        use std::fs;

        crate::test_support::with_isolated_home(|_| {
            let bin = FakeBinGuard::install(
                "yarn",
                r#"#!/bin/sh
case "$*" in
    --version) echo 4.0.0 ;;
    'install --immutable')
        mkdir -p node_modules packages/a/node_modules .yarn
        printf installed > node_modules/main
        printf member > packages/a/node_modules/unhoisted
        printf state > .yarn/install-state.gz
        printf built > postinstall-output ;;
    'run postinstall')
        test -f .yarn/install-state.gz || exit 1
        printf built > postinstall-output ;;
    *) exit 64 ;;
esac
"#,
            );
            homeboy_test_support::write_executable(
                bin._bin.path().join("node"),
                "#!/bin/sh\necho node-fixture\n",
                0o755,
            )
            .unwrap();
            let family = tempfile::tempdir().unwrap();
            let mut spec: serde_json::Value =
                serde_json::from_str(&bin.local_runner_spec("yarn-cache")).unwrap();
            spec["workspace_root"] = serde_json::json!(family.path());
            crate::create(&spec.to_string(), false).unwrap();

            let hydrate = |member_manifest: &str| {
                let workspace = tempfile::tempdir_in(family.path()).unwrap();
                let root = workspace.path();
                for dir in ["packages/a", "packages/b"] {
                    fs::create_dir_all(root.join(dir)).unwrap();
                }
                let adapter: serde_json::Value = serde_json::from_str(include_str!(
                    "../../../../../extensions/dependency-adapters/examples/nodejs.json"
                ))
                .unwrap();
                fs::write(
                    root.join("homeboy.json"),
                    serde_json::json!({"id": "yarn-cache", "deps": adapter}).to_string(),
                )
                .unwrap();
                fs::write(
                    root.join("package.json"),
                    r#"{"packageManager":"yarn@4.0.0","workspaces":{"packages":["packages/*"]},"dependencies":{"dep":"1.0.0"},"scripts":{"postinstall":"fixture"}}"#,
                )
                .unwrap();
                fs::write(root.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
                fs::write(root.join("yarn.lock"), "same-lockfile").unwrap();
                fs::write(root.join("packages/a/package.json"), member_manifest).unwrap();
                fs::write(root.join("packages/b/package.json"), "{}").unwrap();
                let path = root.to_str().unwrap();
                let result = hydrate_lab_workspace_dependencies("yarn-cache", path, path).unwrap();
                assert!(fs::read_to_string(root.join("packages/a/node_modules/unhoisted")).is_ok());
                assert!(root.join(".yarn/install-state.gz").is_file());
                assert_eq!(
                    fs::read_to_string(root.join("postinstall-output")).unwrap(),
                    "built"
                );
                assert!(!root.join("packages/b/node_modules").exists());
                result.steps[0].cache
            };
            assert_eq!(hydrate(r#"{"name":"a"}"#), Some(HydrationCacheStatus::Miss));
            assert_eq!(hydrate(r#"{"name":"a"}"#), Some(HydrationCacheStatus::Hit));
            assert_eq!(
                hydrate(r#"{"name":"a","version":"2.0.0"}"#),
                Some(HydrationCacheStatus::Miss)
            );
        });
    }

    /// A non-zero provider install exit fails hydration before the executor
    /// starts, classified as workspace setup.
    #[test]
    fn hydration_failure_fails_before_executor() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install(
                "fixture-tool",
                "#!/bin/sh\nprintf '@fixture/browser@1.0.0 failed to build\\n'\nprintf 'fixture failure' >&2\nexit 2\n",
            );
            crate::create(&path_guard.local_runner_spec("lab-local"), false)
                .expect("create local runner");

            let project = tempfile::tempdir().expect("project tempdir");
            let manifest = r#"{"id":"fixture-deps","deps":{
                "provider": "declared-provider",
                "commands": { "install": { "argv": ["fixture-tool", "install"] } }
            }}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest)
                .expect("provider manifest");
            let remote = tempfile::tempdir().expect("remote workspace");
            std::fs::write(remote.path().join("homeboy.json"), manifest)
                .expect("remote provider manifest");

            let error = hydrate_lab_workspace_dependencies(
                "lab-local",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
            )
            .expect_err("failing install fails hydration");

            assert_eq!(error.code, ErrorCode::DependencyHydrationFailed);
            assert_eq!(error.retryable, Some(false));
            assert!(error
                .message
                .contains("@fixture/browser@1.0.0 failed to build"));
            assert!(error.message.contains("stderr: fixture failure"));
            assert_eq!(error.details["pre_execution_phase"], "dependency_hydration");
            assert_eq!(error.details["classification"], "workspace_setup");
            assert_eq!(error.details["provider_id"], "declared-provider");
            assert_eq!(error.details["exit_code"], 2);
        });
    }

    /// Hydration runs for materialized workspace commands, including non-agent
    /// workloads such as bench/rig offloads.
    #[test]
    fn hydration_runs_for_materialized_workspace_jobs() {
        crate::test_support::with_isolated_home(|_| {
            let path_guard = FakeBinGuard::install(
                "fixture-tool",
                "#!/bin/sh\nprintf '%s\\n' hydrated > workspace-hydrated.txt\n",
            );
            crate::create(&path_guard.local_runner_spec("lab-local"), false)
                .expect("create local runner");

            let project = tempfile::tempdir().expect("project tempdir");
            let manifest = r#"{"id":"fixture-deps","deps":{
                "provider": "declared-provider",
                "commands": { "install": { "argv": ["fixture-tool", "install"] } }
            }}"#;
            std::fs::write(project.path().join("homeboy.json"), manifest)
                .expect("provider manifest");
            let remote = tempfile::tempdir().expect("remote workspace");
            std::fs::write(remote.path().join("homeboy.json"), manifest)
                .expect("remote provider manifest");

            let result = hydrate_for_lab_workspace_exec_internal(
                false,
                "lab-local",
                &project.path().display().to_string(),
                &remote.path().display().to_string(),
                base_lab_plan(None),
                None,
                None,
                None,
            )
            .expect("workspace command hydrates");

            match result.record {
                LabWorkspaceHydrationRecord::Applied(output) => {
                    assert_eq!(output.status, "hydrated");
                    assert_eq!(output.steps.len(), 1);
                }
                other => panic!("expected Applied, got {other:?}"),
            }
            assert_eq!(
                std::fs::read_to_string(remote.path().join("workspace-hydrated.txt"))
                    .expect("hydration marker"),
                "hydrated\n"
            );
        });
    }

    #[test]
    fn hydration_resolves_extension_entrypoint_from_runner_home() {
        crate::test_support::with_isolated_home(|controller_home| {
            let runner_home = tempfile::tempdir().expect("runner home");
            let extension_id = "fixture-runtime";
            let entrypoint = "scripts/install.sh";
            let runner_script = runner_home
                .path()
                .join(".config/homeboy/extensions")
                .join(extension_id)
                .join(entrypoint);
            std::fs::create_dir_all(runner_script.parent().expect("script parent"))
                .expect("runner extension directory");
            homeboy_test_support::write_executable(
                &runner_script,
                "#!/bin/sh\nprintf '%s\\n' \"$1\" > hydrated-by-runner-extension.txt\n",
                0o755,
            )
            .expect("runner extension script");

            crate::create(
                &serde_json::json!({
                    "id": "lab-local",
                    "kind": "local",
                    "env": { "HOME": runner_home.path() },
                })
                .to_string(),
                false,
            )
            .expect("create local runner");
            let workspace = tempfile::tempdir().expect("workspace");
            let invocation = deps::DependencyInstallInvocation::ExtensionEntrypoint {
                extension_id: extension_id.to_string(),
                entrypoint: entrypoint.to_string(),
                argv: vec!["sh".to_string(), "install".to_string()],
                entrypoint_index: 1,
            };

            assert_eq!(
                invocation.display_argv(),
                [
                    "sh".to_string(),
                    format!("~/.config/homeboy/extensions/{extension_id}/{entrypoint}"),
                    "install".to_string(),
                ]
            );
            let command = runner_hydration_command(&invocation).expect("runner command");
            assert!(!command
                .join(" ")
                .contains(&controller_home.path().display().to_string()));
            let (output, exit_code) = exec(
                "lab-local",
                RunnerExecOptions::raw_command(command)
                    .with_cwd(&workspace.path().display().to_string())
                    .without_evidence_mirror(),
            )
            .expect("runner executes extension entrypoint");

            assert_eq!(exit_code, 0, "{}", output.stderr);
            assert_eq!(
                std::fs::read_to_string(workspace.path().join("hydrated-by-runner-extension.txt"))
                    .expect("runner extension marker"),
                "install\n"
            );
        });
    }

    #[test]
    fn hydration_missing_runner_extension_entrypoint_fails_actionably() {
        crate::test_support::with_isolated_home(|_controller_home| {
            let runner_home = tempfile::tempdir().expect("runner home");
            crate::create(
                &serde_json::json!({
                    "id": "lab-local",
                    "kind": "local",
                    "env": { "HOME": runner_home.path() },
                })
                .to_string(),
                false,
            )
            .expect("create local runner");
            let workspace = tempfile::tempdir().expect("workspace");
            let invocation = deps::DependencyInstallInvocation::ExtensionEntrypoint {
                extension_id: "missing-runtime".to_string(),
                entrypoint: "scripts/install.sh".to_string(),
                argv: vec!["sh".to_string(), "install".to_string()],
                entrypoint_index: 1,
            };
            let command = runner_hydration_command(&invocation).expect("runner command");
            let (output, exit_code) = exec(
                "lab-local",
                RunnerExecOptions::raw_command(command)
                    .with_cwd(&workspace.path().display().to_string())
                    .without_evidence_mirror(),
            )
            .expect("runner executes command");

            assert_eq!(exit_code, 127);
            assert!(output
                .stderr
                .contains("runner-local extension `missing-runtime`"));
            assert!(output
                .stderr
                .contains("Install or refresh that extension on the runner"));
        });
    }
}
