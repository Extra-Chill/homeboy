use crate::component::{self, Component};
use crate::cooperative_control::CooperativeControl;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod checkout_reuse;
mod dependency_graph;
mod output_cache;
mod stack_refresh;
mod stack_source;
#[cfg(test)]
mod stack_source_tests;
mod submodules;
pub(crate) mod tool_preflight;
mod worktree_hydration;
pub use submodules::{
    hydrate_git_submodules, plan_git_submodule_setup, SUBMODULE_HYDRATION_PROVIDER_ID,
    SUBMODULE_HYDRATION_TIMEOUT,
};
pub use tool_preflight::{
    is_nested_repository, missing_dependency_tools, DependencyToolVersionMismatch,
    MissingDependencyTool, PackageManagerVersionCheck,
};
pub use worktree_hydration::{
    hydrate, hydrate_value, DependencyHydrateProvider, DependencyHydrateProviderResult,
    DependencyHydrateResult,
};
#[path = "deps_provider.rs"]
pub(crate) mod provider;

pub use dependency_graph::{
    stack_apply, stack_apply_plan, stack_outdated, stack_outdated_for_component, stack_plan,
    stack_plan_from_components, stack_status, DependencyStackApplyResult, DependencyStackApplyStep,
    DependencyStackCommandResult, DependencyStackEdgeOutdatedState,
    DependencyStackEdgeOutdatedStatus, DependencyStackEdgeStatus, DependencyStackOutdatedStatus,
    DependencyStackPlan, DependencyStackPlanStep, DependencyStackStatus,
};
/// Dependency metadata read without invoking package managers or provider scripts.
#[derive(Debug, Default)]
pub struct DependencyDeclarations {
    pub identities: std::collections::BTreeSet<String>,
    pub packages: Vec<DependencyDeclaration>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyDeclaration {
    pub package: DependencyPackage,
    pub manifest: Option<PathBuf>,
    pub lockfile: Option<PathBuf>,
}

pub fn dependency_declarations(component: &Component) -> Result<DependencyDeclarations> {
    provider::static_dependency_snapshot(component, Path::new(&component.local_path))
}

pub use stack_refresh::{
    stack_refresh, stack_refresh_for_component, stack_refresh_nonbreaking_for_component,
    DependencyStackBreakingVerdict, DependencyStackEdgeRefreshResult,
    DependencyStackEdgeRefreshState, DependencyStackRefreshResult,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencyPackage {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_section: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked_reference: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyStatus {
    pub component_id: String,
    pub component_path: String,
    pub package_manager: String,
    pub packages: Vec<DependencyPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencyUpdateResult {
    pub component_id: String,
    pub component_path: String,
    pub package_manager: String,
    pub package: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_constraint: Option<String>,
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<DependencyPackage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<DependencyPackage>,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<DependencyCommandResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<DependencyCommandResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencyCommandResult {
    pub command: Vec<String>,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyInstallResult {
    pub component_id: String,
    pub component_path: String,
    pub package_manager: String,
    /// One entry per dependency provider that ran an install. Providers that
    /// report nothing to install (e.g. no manifest detected) are omitted.
    pub installs: Vec<DependencyCommandResult>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DependencyHydrationStatus {
    Reused,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DependencyHydrationTermination {
    NotStarted,
    Completed,
    ExitFailure,
    TimedOut,
    NoProgress,
    Cancelled,
    SpawnFailed,
    OutputValidationFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencyHydrationOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cache: Option<HydrationCacheStatus>,
    pub schema: String,
    pub workspace: String,
    pub package_root: String,
    pub provider_id: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    pub reason: String,
    /// Download-cache mappings visible to dependency setup.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub download_cache: BTreeMap<String, String>,
    /// Declared auth source by env name, or `unavailable`; never credential values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub download_auth: BTreeMap<String, String>,
    pub termination: DependencyHydrationTermination,
    /// Number of install command tries; zero when installation was not attempted.
    #[serde(default)]
    pub install_attempts: u32,
    pub status: DependencyHydrationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_outputs: Vec<String>,
}

/// Errno names a package manager prints when it cannot reach the network.
const NETWORK_ERRNOS: [&str; 7] = [
    "ETIMEDOUT",
    "ESOCKETTIMEDOUT",
    "ENETUNREACH",
    "EHOSTUNREACH",
    "ECONNRESET",
    "ECONNREFUSED",
    "EAI_AGAIN",
];

impl DependencyHydrationOutcome {
    /// Whether another try can succeed: Homeboy's watchdog stopped the
    /// install, or the install exited after failing to reach the network.
    /// An install that exited on its own for any other reason fails the same
    /// way again.
    pub fn is_transient(&self) -> bool {
        matches!(
            self.termination,
            DependencyHydrationTermination::NoProgress | DependencyHydrationTermination::TimedOut
        ) || self.network_failure()
    }

    /// Whether the install exited because it could not reach the network.
    pub fn network_failure(&self) -> bool {
        self.termination == DependencyHydrationTermination::ExitFailure
            && self
                .stderr
                .lines()
                .chain(self.stdout.lines())
                .any(is_network_error_line)
    }

    /// The `(stream, line)` that best explains the failure: a network error,
    /// else the last line an error marker opens, else the last line that
    /// mentions an error, else the last meaningful line. A closing summary
    /// such as `Failed with errors in 11m` only mentions errors, so the error
    /// it summarizes outranks it. Warnings and npm's exit/path/command headers
    /// never explain a failure.
    pub fn failure_line(&self) -> Option<(&'static str, &str)> {
        let streams = [("stderr", &self.stderr), ("stdout", &self.stdout)];
        let preferences: [fn(&str) -> bool; 4] = [
            is_network_error_line,
            is_error_marker_line,
            is_error_line,
            |_| true,
        ];
        preferences.into_iter().find_map(|prefers| {
            streams.iter().find_map(|(stream, text)| {
                text.lines()
                    .rev()
                    .map(str::trim)
                    .filter(|line| explains_failure(line))
                    .find(|line| prefers(line))
                    .map(|line| (*stream, line))
            })
        })
    }
}

/// A bounded excerpt of one failed install output stream that keeps its
/// cause: the latest error lines with the lines that follow them, then the
/// closing lines, in output order with `…` marking omitted runs. A long
/// install's first bytes are progress and its last line is usually a summary
/// ("Failed with errors"), so neither alone explains the failure. The full
/// stream stays in the run's setup evidence.
pub fn failure_output_excerpt(text: &str) -> String {
    const ERROR_CONTEXT_LINES: usize = 6;
    const MAX_ERROR_LINES: usize = 40;
    const TAIL_LINES: usize = 20;
    const MAX_LINE_BYTES: usize = 400;
    const MAX_EXCERPT_BYTES: usize = 8 * 1024;
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut keep = vec![false; lines.len()];
    let mut error_lines = 0;
    for (index, line) in lines.iter().enumerate().rev() {
        if error_lines >= MAX_ERROR_LINES {
            break;
        }
        let line = line.trim();
        if explains_failure(line) && is_error_marker_line(line) {
            let end = (index + ERROR_CONTEXT_LINES).min(lines.len() - 1);
            for kept in keep[index..=end].iter_mut().filter(|kept| !**kept) {
                *kept = true;
                error_lines += 1;
            }
        }
    }
    for kept in keep.iter_mut().rev().take(TAIL_LINES) {
        *kept = true;
    }
    let mut excerpt = Vec::new();
    let mut omitted = false;
    for (line, kept) in lines.iter().zip(keep) {
        if !kept {
            omitted = true;
            continue;
        }
        if std::mem::take(&mut omitted) {
            excerpt.push("…".to_string());
        }
        excerpt.push(bounded_line(line, MAX_LINE_BYTES));
    }
    // Over budget, the latest lines are the ones that explain the exit.
    let mut bytes: usize = excerpt.iter().map(|line| line.len() + 1).sum();
    let mut first = 0;
    while bytes > MAX_EXCERPT_BYTES && first < excerpt.len() {
        bytes -= excerpt[first].len() + 1;
        first += 1;
    }
    let mut excerpt = excerpt.split_off(first);
    if first > 0 && excerpt.first().is_some_and(|line| line != "…") {
        excerpt.insert(0, "…".to_string());
    }
    excerpt.join("\n")
}

fn bounded_line(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let mut end = max_bytes;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

fn is_network_error_line(line: &str) -> bool {
    NETWORK_ERRNOS.iter().any(|errno| line.contains(errno))
}

/// A line an error marker opens (`Error:`, `ERR_*`, `error ...`, npm's
/// `npm error`/`npm ERR!` prefixes), as opposed to one that only mentions
/// errors.
fn is_error_marker_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.contains("ERR_")
        || line.contains("Error:")
        || lower.starts_with("error")
        || lower.starts_with("npm error ")
        || lower.starts_with("npm err! ")
}

fn is_error_line(line: &str) -> bool {
    is_error_marker_line(line) || line.to_ascii_lowercase().contains(" error")
}

fn explains_failure(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let npm_body = lower
        .strip_prefix("npm error ")
        .or_else(|| lower.strip_prefix("npm err! "));
    !line.is_empty()
        && !lower.starts_with("npm warn")
        && !lower.starts_with("warning")
        && !line.contains("DeprecationWarning")
        && !line.contains("--trace-deprecation")
        && !line.contains("--trace-warnings")
        && !npm_body.is_some_and(|body| {
            ["code ", "path ", "command ", "a complete log"]
                .iter()
                .any(|header| body.starts_with(header))
        })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HydrationCacheStatus {
    Hit,
    Miss,
    Bypassed,
}

#[derive(Debug, Clone)]
pub struct DependencyHydrationProgress {
    pub provider_id: String,
    pub phase: String,
    pub current: Option<String>,
    pub last_progress_ms_ago: Option<u128>,
}

#[derive(Debug, Clone, Default)]
pub struct DependencyHydrationEnvironment {
    /// Enable runner-owned download caches for isolated gates.
    pub isolate_download_cache: bool,
    pub clear: bool,
    pub remove: Vec<String>,
    pub set: BTreeMap<String, String>,
}

pub struct DependencyHydrationPolicy {
    pub timeout: Duration,
    /// Optional shared ceiling for a setup that hydrates several roots.
    pub deadline: Option<Instant>,
    pub no_progress_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_progress: Arc<dyn Fn(&DependencyHydrationProgress) + Send + Sync>,
    pub environment: DependencyHydrationEnvironment,
    /// Do not hydrate providers whose install directory is outside the target.
    pub restrict_to_target: bool,
}

impl Default for DependencyHydrationPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30 * 60),
            deadline: None,
            no_progress_timeout: Duration::from_secs(5 * 60),
            heartbeat_interval: Duration::from_secs(5),
            is_cancelled: Arc::new(|| false),
            on_progress: Arc::new(|_| {}),
            environment: DependencyHydrationEnvironment::default(),
            restrict_to_target: false,
        }
    }
}

impl DependencyHydrationPolicy {
    fn operation_deadline(&self) -> Instant {
        let per_call = Instant::now() + self.timeout;
        self.deadline
            .map_or(per_call, |deadline| deadline.min(per_call))
    }
}

const DEPENDENCY_HYDRATION_SCHEMA: &str = "homeboy/dependency-hydration-outcome/v1";
const DEPENDENCY_HYDRATION_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;
// Declared dependency commands are not required to emit HOMEBOY_PROGRESS.
// Give a freshly spawned command a scheduler-safe startup window before the
// structured-progress watchdog can classify it as stalled.
const DEPENDENCY_HYDRATION_MIN_NO_PROGRESS_TIMEOUT: Duration = Duration::from_secs(1);

/// Time a hydration spent waiting on another workspace's install of the same
/// lockfile outputs.
pub const HYDRATION_CACHE_WAIT_PHASE: &str = "stage.dependency_hydration.cache_wait";
/// Time a hydration spent copying cached install outputs into the workspace.
const HYDRATION_CACHE_RESTORE_PHASE: &str = "stage.dependency_hydration.cache_restore";
/// Time a hydration spent saving a fresh install's outputs to the cache.
const HYDRATION_CACHE_PUBLISH_PHASE: &str = "stage.dependency_hydration.cache_publish";
/// Time a hydration spent running the provider's install command.
pub const HYDRATION_INSTALL_PHASE: &str = "stage.dependency_hydration.install";

const HYDRATION_AFTER_RESTORE_PHASE: &str = "stage.dependency_hydration.after_restore";

/// Hydrate dependencies through provider-declared reusable-state, install, and
/// output contracts. Package manifests, command argv, and freshness semantics
/// remain provider-owned; this function only supervises and records outcomes.
pub fn hydrate_declared_dependencies(
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
) -> Result<Vec<DependencyHydrationOutcome>> {
    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .time_with_outcome::<_, crate::Error>(
            "stage.dependency_hydration",
            || {
                hydrate_declared_dependencies_for_component(
                    path,
                    workspace,
                    package_root,
                    policy,
                    None,
                )
            },
            |outcomes| {
                outcomes
                    .iter()
                    .any(|outcome| outcome.status == DependencyHydrationStatus::Failed)
            },
        )
}

/// Hydrate declared dependencies using a component identity already recorded at
/// admission. When `component_id` is known, the worktree path is not re-resolved.
/// This per-root primitive is untimed; callers time their complete hydration operation.
pub fn hydrate_declared_dependencies_for_component(
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
    component_id: Option<&str>,
) -> Result<Vec<DependencyHydrationOutcome>> {
    let deadline = policy.operation_deadline();
    match resolve_dependency_hydration_component_until(
        path,
        workspace,
        package_root,
        policy,
        deadline,
        component_id,
    )? {
        DependencyHydrationComponent::Resolved(component) => {
            hydrate_declared_dependencies_unlocked(
                &component,
                path,
                workspace,
                package_root,
                policy,
                deadline,
                None,
                &mut DependencyHydrationRoots::default(),
            )
            .map(|(outcomes, _leases)| outcomes)
        }
        DependencyHydrationComponent::Unavailable => Ok(Vec::new()),
        DependencyHydrationComponent::DeadlineExceeded(outcome) => Ok(vec![outcome]),
    }
}

pub use provider::DependencyDiscovery;

/// Component resolution preserves the hydration deadline and unavailable-component
/// behavior without requiring callers to repeat resolution for each package root.
pub enum DependencyHydrationComponent {
    Resolved(Component),
    Unavailable,
    DeadlineExceeded(DependencyHydrationOutcome),
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static HYDRATION_COMPONENT_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Number of hydration component resolutions on this thread (for regression tests).
#[cfg(any(test, feature = "test-support"))]
pub fn hydration_component_resolution_count() -> usize {
    HYDRATION_COMPONENT_RESOLUTIONS.with(|count| count.get())
}

/// Resolve once for a checkout under a fresh hydration deadline.
pub fn resolve_dependency_hydration_component(
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
    component_id: Option<&str>,
) -> Result<DependencyHydrationComponent> {
    resolve_dependency_hydration_component_until(
        path,
        workspace,
        package_root,
        policy,
        policy.operation_deadline(),
        component_id,
    )
}

fn resolve_dependency_hydration_component_until(
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
    deadline: Instant,
    component_id: Option<&str>,
) -> Result<DependencyHydrationComponent> {
    #[cfg(any(test, feature = "test-support"))]
    HYDRATION_COMPONENT_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    let component_path_arg = path.display().to_string();
    let component_id = component_id.map(str::to_string);
    Ok(
        match run_with_hydration_deadline(policy, deadline, move |_| {
            // The checkout's own homeboy.json is what its gates run against.
            // An admitted ID it does not declare (a registry name for a
            // repository that later added a root component) must not leave
            // the checkout without dependencies (#20167).
            Ok(component::resolve_effective(
                component_id.as_deref(),
                Some(&component_path_arg),
                None,
            )
            .or_else(|error| match component_id {
                Some(_) => component::resolve_effective(None, Some(&component_path_arg), None),
                None => Err(error),
            })
            .ok())
        })? {
            Some(Some(component)) => DependencyHydrationComponent::Resolved(component),
            Some(None) => DependencyHydrationComponent::Unavailable,
            None => DependencyHydrationComponent::DeadlineExceeded(deadline_hydration_outcome(
                policy,
                workspace,
                package_root,
            )),
        },
    )
}

/// The package-manager roots already selected in one workspace hydration, or
/// successfully prepared in the checkout verified by the gate executor.
#[derive(Default, Serialize, Deserialize)]
pub struct DependencyHydrationRoots(std::collections::BTreeSet<(PathBuf, String)>);

pub const PREPARED_DEPENDENCY_ROOTS_ENV: &str = "HOMEBOY_PREPARED_DEPENDENCY_ROOTS";

impl DependencyHydrationRoots {
    /// Decode an executor's declaration as a whole. A partial declaration
    /// is not evidence that setup can be skipped.
    pub fn from_environment(name: &str) -> Option<Self> {
        let roots: Self = serde_json::from_str(&std::env::var(name).ok()?).ok()?;
        roots
            .0
            .iter()
            .all(|(cwd, provider)| cwd.is_absolute() && !provider.is_empty())
            .then_some(roots)
    }
}

impl FromIterator<(PathBuf, String)> for DependencyHydrationRoots {
    fn from_iter<T: IntoIterator<Item = (PathBuf, String)>>(roots: T) -> Self {
        Self(roots.into_iter().collect())
    }
}

impl<'a> FromIterator<&'a DependencyHydrationOutcome> for DependencyHydrationRoots {
    fn from_iter<T: IntoIterator<Item = &'a DependencyHydrationOutcome>>(outcomes: T) -> Self {
        outcomes
            .into_iter()
            .filter_map(|outcome| match outcome.status {
                DependencyHydrationStatus::Succeeded | DependencyHydrationStatus::Reused => {
                    Path::new(&outcome.cwd)
                        .canonicalize()
                        .ok()
                        .map(|cwd| (cwd, outcome.provider_id.clone()))
                }
                DependencyHydrationStatus::Failed => None,
            })
            .collect()
    }
}

/// Hydrate one root from a previously resolved component, with its own deadline.
/// Share `roots` across the discovery walk so overlapping selections install once.
/// Retain the returned leases if a gate will use the stores after hydration.
pub fn hydrate_declared_dependencies_with_component(
    component: &Component,
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
    roots: &mut DependencyHydrationRoots,
) -> Result<(Vec<DependencyHydrationOutcome>, Vec<DownloadCacheLease>)> {
    hydrate_declared_dependencies_unlocked(
        component,
        path,
        workspace,
        package_root,
        policy,
        policy.operation_deadline(),
        None,
        roots,
    )
}

/// Prepare a comparison checkout using the normal dependency hydration pipeline.
/// When both checkouts declare the same keyed install, try copying its outputs
/// from the candidate before using the shared cache or running an install.
pub(crate) fn hydrate_comparison_dependencies(
    component: &Component,
    path: &Path,
    candidate: &Path,
) -> Result<Vec<DependencyHydrationOutcome>> {
    let policy = DependencyHydrationPolicy::default();
    hydrate_declared_dependencies_unlocked(
        component,
        path,
        "lint_changed_since_baseline",
        ".",
        &policy,
        Instant::now() + policy.timeout,
        Some(candidate),
        &mut DependencyHydrationRoots::default(),
    )
    .map(|(outcomes, _leases)| outcomes)
}

/// A command in a provider's hydration plan. Install and restore are
/// conditional on the reusable-state probe and the output cache at runtime.
#[derive(Debug, Clone, Serialize)]
pub struct DependencySetupCommand {
    pub provider_id: String,
    pub action: &'static str,
    pub argv: Vec<String>,
    pub cwd: String,
}

impl DependencySetupCommand {
    pub fn new(
        provider_id: &str,
        action: &'static str,
        argv: &[String],
        cwd: &Path,
        root: &Path,
    ) -> Self {
        let relative = cwd.strip_prefix(root).unwrap_or(cwd);
        Self {
            provider_id: crate::redaction::redact_string(provider_id),
            action,
            argv: crate::redaction::redact_argv(argv),
            cwd: crate::redaction::redact_string(
                if relative.as_os_str().is_empty() {
                    std::borrow::Cow::Borrowed(".")
                } else {
                    relative.to_string_lossy()
                }
                .as_ref(),
            ),
        }
    }
}

fn provider_hydration_plans(
    provider: &provider::DependencyProvider,
    component: &Component,
    path: &Path,
    restrict_to_target: bool,
    control: &CooperativeControl,
) -> Result<Vec<provider::DependencyProviderHydrationPlan>> {
    Ok(provider
        .hydration_plans(component, path, control)?
        .into_iter()
        .filter(|plan| !restrict_to_target || plan.install.cwd.starts_with(path))
        .collect())
}

/// Inspect the same provider plans the hydration executor consumes, without
/// invoking scripts, resolving auth, probing reusable state, touching caches,
/// or installing. Scripted extensions can declare static install hints.
pub fn plan_declared_dependency_setup(
    component: &Component,
    path: &Path,
    checkout: &Path,
    lab: bool,
) -> Result<Vec<DependencySetupCommand>> {
    let mut component = component.clone();
    component.local_path = path.display().to_string();
    let control = CooperativeControl::unbounded();
    let providers =
        provider::resolve_dependency_providers_optional_with_control(&component, path, &control)?;
    let mut commands = Vec::new();
    for provider in providers {
        if let provider::DependencyProvider::Extension(extension) = provider {
            commands.extend(extension.preview_installs(path, checkout, lab)?);
            continue;
        }
        for plan in provider_hydration_plans(&provider, &component, path, false, &control)? {
            let step = |action, command: &provider::DependencyProviderCommand| {
                DependencySetupCommand::new(
                    &plan.provider_id,
                    action,
                    &command.argv(),
                    &command.cwd,
                    checkout,
                )
            };
            if let Some(reusable) = &plan.reusable {
                commands.push(step("assess_reusable_state", &reusable.command));
            }
            commands.push(step("install", &plan.install));
            if let Some(replay) = &plan.after_restore {
                commands.push(step("after_restore", replay));
            }
        }
    }
    Ok(commands)
}

fn hydrate_declared_dependencies_unlocked(
    component: &Component,
    path: &Path,
    workspace: &str,
    package_root: &str,
    policy: &DependencyHydrationPolicy,
    deadline: Instant,
    reuse_from: Option<&Path>,
    roots: &mut DependencyHydrationRoots,
) -> Result<(Vec<DependencyHydrationOutcome>, Vec<DownloadCacheLease>)> {
    let mut component = component.clone();
    if hydration_deadline_expired(policy, deadline) {
        return Ok((
            vec![deadline_hydration_outcome(policy, workspace, package_root)],
            Vec::new(),
        ));
    }
    component.local_path = path.display().to_string();
    let Some(providers) = run_with_hydration_deadline(policy, deadline, |control| {
        provider::resolve_dependency_providers_optional_with_control(&component, path, control)
    })?
    else {
        return Ok((
            vec![deadline_hydration_outcome(policy, workspace, package_root)],
            Vec::new(),
        ));
    };
    let mut leases = Vec::new();
    let mut outcomes = Vec::new();
    let mut cache_mappings = BTreeMap::new();
    let mut auth_mappings = BTreeMap::new();
    let mut secrets = HydrationSecrets::default();
    let mut candidate_plans = None;
    let prepared = DependencyHydrationRoots::from_environment(PREPARED_DEPENDENCY_ROOTS_ENV);

    let mut providers = providers.into_iter();
    let mut pending = std::collections::VecDeque::<(
        provider::DependencyProviderHydrationPlan,
        Vec<(String, String)>,
    )>::new();
    loop {
        if hydration_deadline_expired(policy, deadline) {
            outcomes.push(deadline_hydration_outcome(policy, workspace, package_root));
            break;
        }
        let Some((plan, mut environment)) = pending.pop_front() else {
            let Some(provider) = providers.next() else {
                break;
            };
            let Some(plans) = run_with_hydration_deadline(policy, deadline, |control| {
                let plans = provider_hydration_plans(
                    &provider,
                    &component,
                    path,
                    policy.restrict_to_target,
                    control,
                )?;
                if plans.is_empty() {
                    return Ok(Vec::new());
                }
                let environment = provider.hydration_environment(&component, path)?;
                Ok(plans
                    .into_iter()
                    .map(|plan| (plan, environment.clone()))
                    .collect::<Vec<_>>())
            })?
            else {
                outcomes.push(deadline_hydration_outcome(policy, workspace, package_root));
                break;
            };
            pending.extend(plans);
            continue;
        };
        if hydration_deadline_expired(policy, deadline) {
            outcomes.push(deadline_hydration_outcome(policy, workspace, package_root));
            break;
        }
        if !roots
            .0
            .insert((plan.install.cwd.clone(), plan.provider_id.clone()))
        {
            continue;
        }
        if prepared.as_ref().is_some_and(|prepared| {
            plan.install
                .cwd
                .canonicalize()
                .is_ok_and(|cwd| prepared.0.contains(&(cwd, plan.provider_id.clone())))
        }) {
            outcomes.push(hydration_outcome(
                workspace,
                package_root,
                crate::redaction::redact_string(&plan.provider_id),
                crate::redaction::redact_argv(&plan.install.argv()),
                plan.install.cwd.display().to_string(),
                "prepared_by_gate_setup".to_string(),
                DependencyHydrationTermination::NotStarted,
                DependencyHydrationStatus::Reused,
                None,
                String::new(),
                String::new(),
            ));
            continue;
        }
        let copied_candidate = if let Some(candidate) =
            reuse_from.filter(|candidate| !plan.cache_key_files.is_empty() && candidate.is_dir())
        {
            let plans = candidate_plans.get_or_insert_with(|| {
                checkout_reuse::candidate_plans(&component, candidate, policy, deadline)
            });
            if hydration_deadline_expired(policy, deadline) {
                outcomes.push(deadline_hydration_outcome(policy, workspace, package_root));
                break;
            }
            plans
                .iter()
                .any(|candidate| checkout_reuse::reuse(&plan, candidate))
        } else {
            false
        };
        let provider_id = crate::redaction::redact_string(&plan.provider_id);
        if !copied_candidate || plan.after_restore.is_some() {
            let (auth_environment, auth_evidence) =
                hydration_download_auth(&plan, &policy.environment, &mut secrets)?;
            environment.extend(auth_environment);
            auth_mappings.insert(plan.provider_id.clone(), auth_evidence);
            let (mapping, lease) = hydration_download_cache(&plan, &policy.environment)?;
            leases.extend(lease);
            environment.extend(mapping.clone());
            cache_mappings.insert(provider_id.clone(), mapping);
        }
        let install_command = crate::redaction::redact_argv(&plan.install.argv());
        if !copied_candidate {
            (policy.on_progress)(&DependencyHydrationProgress {
                provider_id: provider_id.clone(),
                phase: "assessing_reusable_state".to_string(),
                current: None,
                last_progress_ms_ago: None,
            });
        }

        let mut stale_reason = "provider_did_not_declare_reusable_state".to_string();
        if let Some(reusable) = plan.reusable.as_ref().filter(|_| !copied_candidate) {
            let assessment = run_hydration_command(
                &reusable.command,
                &provider_id,
                "assessing_reusable_state",
                &environment,
                &secrets,
                policy,
                deadline,
            );
            let reusable_command = crate::redaction::redact_argv(&reusable.command.argv());
            let reusable_reason = crate::redaction::redact_string(&reusable.reusable_reason);
            stale_reason = crate::redaction::redact_string(&reusable.stale_reason);
            if assessment.termination != DependencyHydrationTermination::Completed {
                outcomes.push(hydration_outcome(
                    workspace,
                    package_root,
                    provider_id,
                    reusable_command,
                    reusable.command.cwd.display().to_string(),
                    "reusable_state_assessment_failed".to_string(),
                    assessment.termination,
                    DependencyHydrationStatus::Failed,
                    assessment.exit_code,
                    assessment.stdout,
                    assessment.stderr,
                ));
                break;
            }
            if reusable
                .reusable_exit_codes
                .contains(&assessment.exit_code.unwrap_or(-1))
                && declared_outputs_ready(&plan.install.cwd, &plan.outputs)
            {
                outcomes.push(hydration_outcome(
                    workspace,
                    package_root,
                    provider_id,
                    install_command,
                    plan.install.cwd.display().to_string(),
                    reusable_reason,
                    DependencyHydrationTermination::NotStarted,
                    DependencyHydrationStatus::Reused,
                    None,
                    String::new(),
                    String::new(),
                ));
                continue;
            }
        }

        let probe_environment = policy
            .environment
            .set
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .chain(environment.iter().cloned())
            .collect::<Vec<_>>();
        let output_cache = (!copied_candidate)
            .then(|| output_cache::OutputCache::for_plan(&plan, &probe_environment))
            .flatten();
        // Workspaces sharing a lockfile wait here while one installs, then
        // restore its outputs; time spent waiting is attributed separately
        // from installing (#20028).
        let cache_lease = output_cache.as_ref().and_then(|cache| {
            let _wait = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .into_guard(HYDRATION_CACHE_WAIT_PHASE)
                .with_blocking_reason("dependency_output_cache");
            cache.lock(|| hydration_deadline_expired(policy, deadline))
        });
        if hydration_deadline_expired(policy, deadline) {
            outcomes.push(deadline_hydration_outcome(policy, workspace, package_root));
            break;
        }
        let locked_cache = output_cache.as_ref().filter(|_| cache_lease.is_some());
        if copied_candidate
            || locked_cache.is_some_and(|cache| cache.restore(&plan.install.cwd))
                && declared_outputs_ready(&plan.install.cwd, &plan.outputs)
        {
            let cache_hit = (!copied_candidate).then_some(HydrationCacheStatus::Hit);
            drop(cache_lease);
            if let Some(cache) = locked_cache {
                cache.evict();
            }
            if let Some(replay) = &plan.after_restore {
                let mut phase = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                    .into_guard(HYDRATION_AFTER_RESTORE_PHASE);
                let execution = run_hydration_command(
                    replay,
                    &provider_id,
                    "after_restore",
                    &environment,
                    &secrets,
                    policy,
                    deadline,
                );
                let failed = execution.termination != DependencyHydrationTermination::Completed
                    || execution.exit_code != Some(0);
                phase.complete(failed);
                if failed {
                    let termination =
                        if execution.termination == DependencyHydrationTermination::Completed {
                            DependencyHydrationTermination::ExitFailure
                        } else {
                            execution.termination
                        };
                    let mut outcome = hydration_outcome(
                        workspace,
                        package_root,
                        provider_id,
                        crate::redaction::redact_argv(&replay.argv()),
                        replay.cwd.display().to_string(),
                        "dependency cache restore hook failed".to_owned(),
                        termination,
                        DependencyHydrationStatus::Failed,
                        execution.exit_code,
                        execution.stdout,
                        execution.stderr,
                    );
                    outcome.output_cache = cache_hit;
                    outcomes.push(outcome);
                    break;
                }
            }
            outcomes.push(hydration_outcome(
                workspace,
                package_root,
                provider_id,
                install_command,
                plan.install.cwd.display().to_string(),
                if copied_candidate {
                    "matching_candidate_install"
                } else {
                    "lockfile_output_cache_hit"
                }
                .to_string(),
                DependencyHydrationTermination::NotStarted,
                DependencyHydrationStatus::Reused,
                None,
                String::new(),
                String::new(),
            ));
            outcomes.last_mut().unwrap().output_cache = cache_hit;
            continue;
        }

        (policy.on_progress)(&DependencyHydrationProgress {
            provider_id: provider_id.clone(),
            phase: "installing".to_string(),
            current: None,
            last_progress_ms_ago: None,
        });
        let mut install_attempts = 0;
        let (execution, accepted_exit) = loop {
            install_attempts += 1;
            let mut phase = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .into_guard(HYDRATION_INSTALL_PHASE);
            let execution = run_hydration_command(
                &plan.install,
                &provider_id,
                "installing",
                &environment,
                &secrets,
                policy,
                deadline,
            );
            let accepted_exit = execution
                .exit_code
                .is_some_and(|code| plan.install_success_exit_codes.contains(&code));
            phase.complete(
                execution.termination != DependencyHydrationTermination::Completed
                    || !accepted_exit,
            );
            // Retry only watchdog stops, sharing the original hydration deadline.
            // Cancellation and an exhausted deadline must never start another try.
            if install_attempts >= 3
                || !matches!(
                    execution.termination,
                    DependencyHydrationTermination::NoProgress
                        | DependencyHydrationTermination::TimedOut
                )
                || hydration_deadline_expired(policy, deadline)
            {
                break (execution, accepted_exit);
            }
        };
        if execution.termination != DependencyHydrationTermination::Completed {
            outcomes.push(hydration_outcome(
                workspace,
                package_root,
                provider_id,
                install_command.clone(),
                plan.install.cwd.display().to_string(),
                format!(
                    "install {:?}: {}",
                    execution.termination,
                    install_command.join(" ")
                ),
                execution.termination,
                DependencyHydrationStatus::Failed,
                execution.exit_code,
                execution.stdout,
                execution.stderr,
            ));
            outcomes
                .last_mut()
                .expect("install outcome")
                .install_attempts = install_attempts;
            break;
        }
        let exit_code = execution.exit_code;
        if !accepted_exit {
            outcomes.push(hydration_outcome(
                workspace,
                package_root,
                provider_id,
                install_command.clone(),
                plan.install.cwd.display().to_string(),
                format!(
                    "install exited with code {:?}: {}",
                    exit_code,
                    install_command.join(" ")
                ),
                DependencyHydrationTermination::ExitFailure,
                DependencyHydrationStatus::Failed,
                exit_code,
                execution.stdout,
                execution.stderr,
            ));
            outcomes
                .last_mut()
                .expect("install outcome")
                .install_attempts = install_attempts;
            break;
        }
        let missing_outputs = missing_declared_outputs(&plan.install.cwd, &plan.outputs);
        if !missing_outputs.is_empty() {
            let mut outcome = hydration_outcome(
                workspace,
                package_root,
                provider_id,
                install_command,
                plan.install.cwd.display().to_string(),
                "provider_declared_outputs_missing_after_install".to_string(),
                DependencyHydrationTermination::OutputValidationFailed,
                DependencyHydrationStatus::Failed,
                exit_code,
                execution.stdout,
                execution.stderr,
            );
            outcome.install_attempts = install_attempts;
            outcome.missing_outputs = missing_outputs;
            outcomes.push(outcome);
            break;
        }
        outcomes.push(hydration_outcome(
            workspace,
            package_root,
            provider_id,
            install_command,
            plan.install.cwd.display().to_string(),
            stale_reason,
            DependencyHydrationTermination::Completed,
            DependencyHydrationStatus::Succeeded,
            exit_code,
            String::new(),
            String::new(),
        ));
        let outcome = outcomes.last_mut().expect("install outcome");
        outcome.install_attempts = install_attempts;
        outcome.output_cache = Some(if locked_cache.is_some() {
            HydrationCacheStatus::Miss
        } else {
            HydrationCacheStatus::Bypassed
        });
        if let Some(cache) = locked_cache {
            cache.publish(&plan.install.cwd);
            drop(cache_lease);
            cache.evict();
        }
    }

    for outcome in &mut outcomes {
        // Scrub every evidence string, including provider-declared commands and paths.
        let value = serde_json::to_value(&*outcome).expect("hydration outcome serializes");
        *outcome = serde_json::from_value(secrets.redact_json(value))
            .expect("redaction preserves hydration outcome structure");
        outcome.download_auth = auth_mappings
            .remove(&outcome.provider_id)
            .unwrap_or_default();
        outcome.download_cache = cache_mappings
            .remove(&outcome.provider_id)
            .unwrap_or_default();
    }
    Ok((outcomes, leases))
}

/// Shorter fragments are not credentials and would redact
/// ordinary output text.
const MIN_SECRET_FRAGMENT_LEN: usize = 8;

#[derive(Default)]
struct HydrationSecrets {
    names: Vec<String>,
    values: Vec<String>,
}

impl HydrationSecrets {
    fn register(&mut self, name: &str, value: &str) {
        self.names.push(name.to_string());
        if value.is_empty() {
            return;
        }
        self.values.push(value.to_string());
        // Tools may echo one credential rather than the whole envelope. Register
        // credential-bearing fragments only: JSON string leaves, or `key=value`
        // values. Structural lines such as `{` must never become redaction terms.
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(value) {
            self.register_json_values(&json);
        } else {
            for line in value.lines() {
                let fragment = line.split_once('=').map_or(line, |(_, value)| value);
                self.register_fragment(fragment.trim());
            }
        }
    }

    fn register_fragment(&mut self, fragment: &str) {
        if fragment.len() >= MIN_SECRET_FRAGMENT_LEN {
            self.values.push(fragment.to_string());
        }
    }

    fn register_json_values(&mut self, value: &serde_json::Value) {
        match value {
            serde_json::Value::String(value) => self.register_fragment(value),
            serde_json::Value::Object(values) => {
                for value in values.values() {
                    self.register_json_values(value);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    self.register_json_values(value);
                }
            }
            _ => {}
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut text = text.to_string();
        let mut values = self.values.iter().collect::<Vec<_>>();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        for value in values {
            text = text.replace(value, "[REDACTED]");
        }
        self.names
            .iter()
            .fold(
                crate::redaction::RedactionPolicy::default(),
                |policy, name| policy.with_sensitive_key(name),
            )
            .redact_string(&text)
    }

    fn redact_json(&self, value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::String(text) => serde_json::Value::String(self.redact(&text)),
            serde_json::Value::Array(values) => values
                .into_iter()
                .map(|value| self.redact_json(value))
                .collect(),
            serde_json::Value::Object(values) => serde_json::Value::Object(
                values
                    .into_iter()
                    .map(|(key, value)| (key, self.redact_json(value)))
                    .collect(),
            ),
            value => value,
        }
    }
}

fn hydration_download_auth(
    plan: &provider::DependencyProviderHydrationPlan,
    environment: &DependencyHydrationEnvironment,
    secrets: &mut HydrationSecrets,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    let mut mapping = BTreeMap::new();
    let mut evidence = BTreeMap::new();
    let Some(auth) = plan
        .download_auth
        .as_ref()
        .filter(|_| environment.isolate_download_cache)
    else {
        return Ok((mapping, evidence));
    };
    let invalid = || {
        Error::internal_io(
            "Invalid dependency download-auth declaration or source".to_string(),
            None,
        )
    };
    let file = Path::new(&auth.file);
    if auth.env.is_empty()
        || !auth.env.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphabetic() || byte == b'_' || (index > 0 && byte.is_ascii_digit())
        })
        || file.as_os_str().is_empty()
        || file.is_absolute()
        || file
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(invalid());
    }
    if let Some(value) = environment.set.get(&auth.env) {
        secrets.register(&auth.env, value);
        mapping.insert(auth.env.clone(), value.clone());
        evidence.insert(auth.env.clone(), "operator_override".to_string());
        return Ok((mapping, evidence));
    }
    let home = crate::paths::home_root()?;
    let source = home.join(file);
    // Reject symlinks in every component, including parents, before opening.
    let mut current = home;
    for part in file.components() {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Err(invalid()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                evidence.insert(auth.env.clone(), "unavailable".to_string());
                return Ok((mapping, evidence));
            }
            Err(_) => return Err(invalid()),
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut handle = options.open(&source).map_err(|_| invalid())?;
    let metadata = handle.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(invalid());
        }
    }
    use std::io::Read;
    let mut content = String::new();
    handle.read_to_string(&mut content).map_err(|_| invalid())?;
    secrets.register(&auth.env, &content);
    let value = match auth.mode {
        provider::DependencyDownloadAuthMode::Content => content,
        provider::DependencyDownloadAuthMode::Path => source.display().to_string(),
    };
    // Path itself is public evidence; file contents remain secret in both modes.
    mapping.insert(auth.env.clone(), value);
    evidence.insert(auth.env.clone(), source.display().to_string());
    Ok((mapping, evidence))
}

/// Pass only the download-cache root to nested hydration in an isolated gate.
/// The gate's HOME and Homeboy data root stay isolated.
pub const DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV: &str = "HOMEBOY_DEPENDENCY_DOWNLOAD_CACHE_ROOT";

#[cfg(unix)]
pub use crate::engine::temp::SharedRuntimeCache as DownloadCacheLease;

#[cfg(not(unix))]
pub enum DownloadCacheLease {}

fn hydration_download_cache(
    plan: &provider::DependencyProviderHydrationPlan,
    environment: &DependencyHydrationEnvironment,
) -> Result<(BTreeMap<String, String>, Option<DownloadCacheLease>)> {
    let mut mapping = BTreeMap::new();
    let inherited_root = (!environment.clear
        && !environment
            .remove
            .iter()
            .any(|name| name == DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV))
    .then(|| std::env::var_os(DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV))
    .flatten();
    let gate_root = environment
        .set
        .get(DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| inherited_root.as_ref().map(PathBuf::from));
    let Some(cache) = plan
        .download_cache
        .as_ref()
        .filter(|_| environment.isolate_download_cache || gate_root.is_some())
    else {
        return Ok((mapping, None));
    };
    let directory_names = || std::iter::once(&cache.env).chain(&cache.additional_env);
    let valid_env = directory_names().chain(cache.fixed_env.keys()).all(|name| {
        !name.is_empty()
            && name.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_alphabetic() || byte == b'_' || (index > 0 && byte.is_ascii_digit())
            })
    });
    let valid_id = !plan.provider_id.is_empty()
        && plan.provider_id != "."
        && plan.provider_id != ".."
        && plan
            .provider_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
    if !valid_env || !valid_id || cache.fixed_env.values().any(|value| value.contains('\0')) {
        return Err(Error::internal_io(
            "Invalid dependency download-cache declaration".to_string(),
            None,
        ));
    }
    let override_value = |name: &str| {
        environment.set.get(name).cloned().or_else(|| {
            inherited_root.as_ref()?;
            (!environment.remove.iter().any(|removed| removed == name))
                .then(|| std::env::var(name).ok())
                .flatten()
        })
    };
    mapping.extend(cache.fixed_env.iter().map(|(name, value)| {
        (
            name.clone(),
            override_value(name).unwrap_or_else(|| value.clone()),
        )
    }));
    let mut needs_directory = Vec::new();
    for name in directory_names() {
        if let Some(value) = override_value(name) {
            mapping.insert(name.clone(), value);
        } else {
            needs_directory.push(name.clone());
        }
    }
    if needs_directory.is_empty() {
        return Ok((mapping, None));
    }
    #[cfg(unix)]
    {
        let root = match gate_root {
            Some(root) if root.is_absolute() => root,
            Some(_) => {
                return Err(Error::internal_io(
                    "Dependency download cache root must be absolute".to_string(),
                    None,
                ))
            }
            None => crate::engine::temp::runtime_tmp_root()?,
        };
        // Encode the full ID, including case, to avoid collisions even on
        // case-insensitive filesystems. The store name is not an API.
        use std::fmt::Write;
        let mut key = String::from("dependency-download-");
        for byte in plan.provider_id.bytes() {
            write!(key, "{byte:02x}").expect("format cache name");
        }
        ensure_safe_download_cache_root(&root)?;
        let lease = DownloadCacheLease::acquire_in_root(&root, &key)?;
        let directory = lease.path().display().to_string();
        mapping.extend(
            needs_directory
                .into_iter()
                .map(|name| (name, directory.clone())),
        );
        Ok((mapping, Some(lease)))
    }
    #[cfg(not(unix))]
    Err(Error::internal_io(
        "Shared dependency download caches are not supported on this platform",
        None,
    ))
}

/// Like gate-rust-cache, shared download storage must be runner-owned, private,
/// and a real directory rather than an operator-controlled symlink.
fn ensure_safe_download_cache_root(path: &Path) -> Result<()> {
    let io_error = |error: std::io::Error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("dependency download cache {}", path.display())),
        )
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(io_error)?;
    let metadata = std::fs::symlink_metadata(path).map_err(io_error)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::internal_io(
            "Dependency download cache is not a real directory".to_string(),
            None,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(Error::internal_io(
                "Dependency download cache is not runner-owned".to_string(),
                None,
            ));
        }
        // A runner-owned root created with the default umask (an older
        // `create_dir_all`) is tightened rather than refused: refusing made
        // every lock fail and every install silently bypass the cache (#20431).
        if metadata.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
        }
    }
    Ok(())
}

struct HydrationCommandExecution {
    exit_code: Option<i32>,
    termination: DependencyHydrationTermination,
    stdout: String,
    stderr: String,
}

fn run_hydration_command(
    command: &provider::DependencyProviderCommand,
    provider_id: &str,
    phase: &str,
    environment: &[(String, String)],
    secrets: &HydrationSecrets,
    policy: &DependencyHydrationPolicy,
    deadline: Instant,
) -> HydrationCommandExecution {
    if hydration_deadline_expired(policy, deadline) {
        return HydrationCommandExecution {
            exit_code: None,
            termination: if (policy.is_cancelled)() {
                DependencyHydrationTermination::Cancelled
            } else {
                DependencyHydrationTermination::TimedOut
            },
            stdout: String::new(),
            stderr: String::new(),
        };
    }
    let declared_program = Path::new(&command.program);
    let resolved_program =
        if declared_program.is_relative() && declared_program.components().count() > 1 {
            command.cwd.join(declared_program)
        } else {
            declared_program.to_path_buf()
        };
    let mut process = Command::new(resolved_program);
    if policy.environment.clear {
        process.env_clear();
    }
    for name in &policy.environment.remove {
        process.env_remove(name);
    }
    process.envs(&policy.environment.set);
    // Extension execution context is authoritative, like CI below: inject it
    // after clear/remove/set so even a clean environment retains component context.
    process.envs(environment.iter().map(|(key, value)| (key, value)));
    process
        .args(&command.args)
        .current_dir(&command.cwd)
        // Declared dependency setup is automation, never an interactive shell
        // session. Null stdin prevents prompts from blocking; CI is the
        // conventional signal for package managers that offer non-interactive
        // behavior when running under automation.
        .env("CI", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    homeboy_engine_primitives::command::isolate_process_tree(&mut process);
    let Ok(mut child) = process.spawn() else {
        return HydrationCommandExecution {
            exit_code: None,
            termination: DependencyHydrationTermination::SpawnFailed,
            stdout: String::new(),
            stderr: String::new(),
        };
    };
    let progress = Arc::clone(&policy.on_progress);
    let cancellation = Arc::clone(&policy.is_cancelled);
    let output = match homeboy_engine_primitives::command::wait_with_bounded_output_supervised_with_progress_until(
            &mut child,
            DEPENDENCY_HYDRATION_OUTPUT_LIMIT_BYTES,
            deadline,
            // A zero window disables the no-progress deadline.
            (!policy.no_progress_timeout.is_zero()).then(|| {
                policy
                    .no_progress_timeout
                    .max(DEPENDENCY_HYDRATION_MIN_NO_PROGRESS_TIMEOUT)
            }),
            policy.heartbeat_interval.max(Duration::from_millis(1)),
            move || cancellation() || Instant::now() >= deadline,
            |heartbeat| {
                let mut event = hydration_progress(provider_id, phase, &heartbeat);
                event.phase = secrets.redact(&event.phase);
                event.current = event.current.map(|value| secrets.redact(&value));
                progress(&event);
                Ok(())
            },
        ) {
        Ok(output) => output,
        Err(_) => {
            return HydrationCommandExecution {
                exit_code: None,
                termination: if (policy.is_cancelled)() {
                    DependencyHydrationTermination::Cancelled
                } else if Instant::now() >= deadline {
                    DependencyHydrationTermination::TimedOut
                } else {
                    DependencyHydrationTermination::SpawnFailed
                },
                stdout: String::new(),
                stderr: String::new(),
            };
        }
    };
    use homeboy_engine_primitives::command::SupervisedCommandTermination;
    let termination = match output.termination {
        SupervisedCommandTermination::Completed => DependencyHydrationTermination::Completed,
        // The cancel predicate also fires at the deadline, so a deadline that
        // wins the supervisor's race is still a timeout, not a cancellation.
        SupervisedCommandTermination::Cancelled if !(policy.is_cancelled)() => {
            DependencyHydrationTermination::TimedOut
        }
        SupervisedCommandTermination::Cancelled => DependencyHydrationTermination::Cancelled,
        SupervisedCommandTermination::TimedOut => DependencyHydrationTermination::TimedOut,
        SupervisedCommandTermination::NoProgress => DependencyHydrationTermination::NoProgress,
    };
    HydrationCommandExecution {
        exit_code: output.output.status.code(),
        termination,
        stdout: secrets.redact(&String::from_utf8_lossy(&output.output.stdout)),
        stderr: secrets.redact(&String::from_utf8_lossy(&output.output.stderr)),
    }
}

fn hydration_deadline_expired(policy: &DependencyHydrationPolicy, deadline: Instant) -> bool {
    (policy.is_cancelled)() || Instant::now() >= deadline
}

/// Provider discovery and planning execute under their caller's ownership.
///
/// Providers must use the supplied control point around potentially blocking
/// work. Keeping the operation on the caller thread prevents provider work from
/// continuing after hydration returns.
/// Provider discovery and planning share the command budget rather than each
/// receiving a fresh timeout.
fn run_with_hydration_deadline<T, F>(
    policy: &DependencyHydrationPolicy,
    deadline: Instant,
    operation: F,
) -> Result<Option<T>>
where
    F: FnOnce(&CooperativeControl) -> Result<T>,
{
    let control = CooperativeControl::new(deadline, Arc::clone(&policy.is_cancelled));
    if control.is_cancelled() {
        return Ok(None);
    }
    let result = operation(&control)?;
    if control.is_cancelled() {
        Ok(None)
    } else {
        Ok(Some(result))
    }
}

pub fn deadline_hydration_outcome(
    policy: &DependencyHydrationPolicy,
    workspace: &str,
    package_root: &str,
) -> DependencyHydrationOutcome {
    hydration_outcome(
        workspace,
        package_root,
        "dependency-discovery".to_string(),
        Vec::new(),
        String::new(),
        if (policy.is_cancelled)() {
            "dependency hydration was cancelled".to_string()
        } else {
            "dependency hydration exceeded its total operation deadline".to_string()
        },
        if (policy.is_cancelled)() {
            DependencyHydrationTermination::Cancelled
        } else {
            DependencyHydrationTermination::TimedOut
        },
        DependencyHydrationStatus::Failed,
        None,
        String::new(),
        String::new(),
    )
}

fn hydration_progress(
    provider_id: &str,
    fallback_phase: &str,
    heartbeat: &homeboy_engine_primitives::command::SupervisedCommandHeartbeat,
) -> DependencyHydrationProgress {
    let command_progress = heartbeat.progress.as_ref();
    DependencyHydrationProgress {
        provider_id: provider_id.to_string(),
        phase: command_progress
            .map(|progress| progress.phase.clone())
            .unwrap_or_else(|| fallback_phase.to_string()),
        current: command_progress
            .and_then(|progress| progress.current.as_deref())
            .map(crate::redaction::redact_string),
        last_progress_ms_ago: heartbeat
            .last_progress_elapsed
            .map(|value| value.as_millis()),
    }
}

fn declared_outputs_ready(path: &Path, outputs: &[DependencyInstallOutput]) -> bool {
    missing_declared_outputs(path, outputs).is_empty()
}

fn missing_declared_outputs(path: &Path, outputs: &[DependencyInstallOutput]) -> Vec<String> {
    outputs
        .iter()
        .filter_map(|output| {
            let output_path = path.join(&output.path);
            let ready = match output.kind {
                DependencyInstallOutputKind::Path => output_path.exists(),
                DependencyInstallOutputKind::File => output_path.is_file(),
                DependencyInstallOutputKind::OptionalDirectory => {
                    !output_path.is_symlink() && (!output_path.exists() || output_path.is_dir())
                }
                DependencyInstallOutputKind::Directory => std::fs::read_dir(&output_path)
                    .ok()
                    .and_then(|mut entries| entries.next())
                    .is_some_and(|entry| entry.is_ok()),
            };
            (!ready).then(|| crate::redaction::redact_string(&output_path.display().to_string()))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn hydration_outcome(
    workspace: &str,
    package_root: &str,
    provider_id: String,
    command: Vec<String>,
    cwd: String,
    reason: String,
    termination: DependencyHydrationTermination,
    status: DependencyHydrationStatus,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
) -> DependencyHydrationOutcome {
    DependencyHydrationOutcome {
        schema: DEPENDENCY_HYDRATION_SCHEMA.to_string(),
        workspace: workspace.to_string(),
        package_root: package_root.to_string(),
        provider_id,
        command,
        cwd: crate::redaction::redact_string(&cwd),
        reason: crate::redaction::redact_string(&reason),
        download_cache: BTreeMap::new(),
        download_auth: BTreeMap::new(),
        termination,
        install_attempts: 0,
        output_cache: None,
        status,
        exit_code,
        stdout,
        stderr,
        missing_outputs: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DependencyUpdateOptions {
    pub install: bool,
    pub rebuild: bool,
}

impl Default for DependencyUpdateOptions {
    fn default() -> Self {
        Self {
            install: true,
            rebuild: false,
        }
    }
}

pub fn status(
    component_id: Option<&str>,
    path_override: Option<&str>,
    package_filter: Option<&str>,
) -> Result<DependencyStatus> {
    let (component, path) = resolve_component_path(component_id, path_override)?;
    let providers = provider::resolve_dependency_providers(&component, &path)?;
    let mut statuses = Vec::new();

    for provider in providers {
        statuses.push(provider.status(&component, &path, package_filter)?);
    }

    Ok(combine_provider_statuses(&component, &path, statuses))
}

pub fn status_value(
    component_id: Option<&str>,
    path_override: Option<&str>,
    package_filter: Option<&str>,
) -> Result<serde_json::Value> {
    serialize_dependency_output(
        status(component_id, path_override, package_filter)?,
        "serialize deps status",
    )
}

pub fn update(
    component_id: Option<&str>,
    path_override: Option<&str>,
    package: &str,
    constraint: Option<&str>,
    options: DependencyUpdateOptions,
) -> Result<DependencyUpdateResult> {
    let (component, path) = resolve_component_path(component_id, path_override)?;
    let providers = provider::resolve_dependency_providers(&component, &path)?;

    for provider in providers {
        if provider.handles_package(&component, &path, package)? {
            let mut result = provider.update(&component, &path, package, constraint)?;
            if options.install {
                result.install = provider.install(&component, &path)?;
            }
            if options.rebuild {
                result.rebuild = Some(rebuild_component(&component, &path)?);
            }
            return Ok(result);
        }
    }

    Err(Error::validation_invalid_argument(
        "package",
        format!(
            "No dependency provider for component '{}' manages package '{}'",
            component.id, package
        ),
        Some(package.to_string()),
        None,
    ))
}

pub fn update_value(
    component_id: Option<&str>,
    path_override: Option<&str>,
    package: &str,
    constraint: Option<&str>,
    install: bool,
    rebuild: bool,
) -> Result<serde_json::Value> {
    serialize_dependency_output(
        update(
            component_id,
            path_override,
            package,
            constraint,
            DependencyUpdateOptions { install, rebuild },
        )?,
        "serialize deps update",
    )
}

/// Install a component's dependencies through its resolved dependency providers.
///
/// This is the detection/config-driven replacement for hardcoded
/// per-ecosystem install CI policy: the package manager(s) are chosen by
/// [`provider::resolve_dependency_providers`] based on the manifest and lock
/// files present in the workspace and the component/extension manifest — not
/// by shell literals in the calling environment. CI (or any caller) runs
/// `homeboy component setup` or `homeboy component deps install` and lets core own the
/// policy.
pub fn install(
    component_id: Option<&str>,
    path_override: Option<&str>,
) -> Result<DependencyInstallResult> {
    let (component, path) = resolve_component_path(component_id, path_override)?;
    // Reuse the command-facing resolver so a dependency-less component returns
    // the same actionable "no provider" error as `deps status`/`deps update`.
    provider::resolve_dependency_providers(&component, &path)?;
    Ok(
        install_for_resolved(&component, &path)?.unwrap_or_else(|| DependencyInstallResult {
            component_id: component.id.clone(),
            component_path: path.display().to_string(),
            package_manager: String::new(),
            installs: Vec::new(),
        }),
    )
}

pub fn install_value(
    component_id: Option<&str>,
    path_override: Option<&str>,
) -> Result<serde_json::Value> {
    serialize_dependency_output(
        install(component_id, path_override)?,
        "serialize deps install",
    )
}

/// Run dependency installs for an already-resolved component/workspace pair.
///
/// Shared by [`install`] and the higher-level `component setup` orchestrator so
/// the provider-resolution and best-effort install policy lives in exactly one
/// place.
///
/// Returns `None` when the workspace exposes no dependency provider (nothing to
/// install) so callers can treat a dependency-less component as a no-op.
pub fn install_for_resolved(
    component: &Component,
    path: &Path,
) -> Result<Option<DependencyInstallResult>> {
    let (dependency_root, providers) = resolve_dependency_workspace(component, path)?;
    if providers.is_empty() {
        return Ok(None);
    }

    let mut installs = Vec::new();
    let mut package_managers = Vec::new();
    for provider in providers {
        let package_manager = provider.package_manager_id(component, &dependency_root)?;
        if let Some(result) = provider.install(component, &dependency_root)? {
            package_managers.push(package_manager);
            installs.push(result);
        }
    }

    let package_manager = match package_managers.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        many => many.join(","),
    };

    Ok(Some(DependencyInstallResult {
        component_id: component.id.clone(),
        component_path: dependency_root.display().to_string(),
        package_manager,
        installs,
    }))
}

/// Resolve providers from the component path, then walk to the repository root
/// so monorepo components can use a workspace-level dependency provider.
fn resolve_dependency_workspace(
    component: &Component,
    path: &Path,
) -> Result<(PathBuf, Vec<provider::DependencyProvider>)> {
    let repository_root = crate::git::get_git_root(&path.display().to_string())
        .ok()
        .map(PathBuf::from);
    let canonical_repository_root = repository_root
        .as_ref()
        .and_then(|root| root.canonicalize().ok());
    let mut candidate = path.to_path_buf();

    loop {
        let control = CooperativeControl::unbounded();
        let providers = provider::resolve_dependency_providers_optional_with_control(
            component, &candidate, &control,
        )?;
        if !providers.is_empty() {
            return Ok((candidate, providers));
        }
        if repository_root.as_deref() == Some(candidate.as_path())
            || candidate.canonicalize().ok().as_ref() == canonical_repository_root.as_ref()
        {
            break;
        }
        let Some(parent) = candidate.parent() else {
            break;
        };
        candidate = parent.to_path_buf();
        if repository_root.is_none() {
            break;
        }
    }

    Ok((path.to_path_buf(), Vec::new()))
}

/// A single provider's dependency-install command for a detected workspace,
/// without executing it. Produced by [`dependency_install_plan`] so callers
/// (e.g. Lab workspace hydration) can detect providers on the controller using
/// the existing machinery and run the same install command on a runner (#7366).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyInstallPlanStep {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter_id: Option<String>,
    /// Dependency-provider id reporting the manifest that triggered detection.
    /// Matches the `package_manager` reported by `deps status` for the same
    /// provider.
    pub provider_id: String,
    /// Portable install invocation the runner can execute without receiving a
    /// controller-local extension path.
    pub invocation: DependencyInstallInvocation,
    /// Provider command root relative to the workspace passed to
    /// [`dependency_install_plan`]. Consumers materialize this same relative
    /// root on another machine before running the command or checking outputs.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace_relative_root: String,
    /// Filesystem outputs that prove this provider's install/build preparation
    /// is present in a materialized workspace.
    pub outputs: Vec<DependencyInstallOutput>,
    /// Lockfile-backed cache inputs relative to the provider's install root.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cache_key_files: Vec<PathBuf>,
    /// Package manager environment variable for shared downloads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_cache_env: Option<String>,
    /// Workspace-local setup to repeat after restoring dependency trees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_restore: Option<Vec<String>>,
}

impl DependencyInstallPlanStep {
    /// Output copies can repeat a locked install, but do not run independent
    /// lifecycle hooks on paths that have historically skipped those plans.
    pub fn allows_output_copy(&self) -> bool {
        match &self.invocation {
            DependencyInstallInvocation::Argv { argv } => {
                restore_allows_output_copy(self.after_restore.as_ref(), argv)
            }
            DependencyInstallInvocation::ExtensionEntrypoint { .. } => self.after_restore.is_none(),
        }
    }
}

fn restore_allows_output_copy<T: PartialEq>(replay: Option<&T>, install: &T) -> bool {
    replay.is_none_or(|command| command == install)
}

/// A provider-declared output required before a prepared source can be reused.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyInstallOutput {
    pub path: String,
    pub kind: DependencyInstallOutputKind,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DependencyInstallOutputKind {
    Path,
    File,
    Directory,
    /// A tree the installer may omit (for example, a fully hoisted workspace member).
    OptionalDirectory,
}

/// An install command suitable for crossing a controller/runner boundary.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DependencyInstallInvocation {
    /// A provider command that does not reference an installed extension path.
    Argv { argv: Vec<String> },
    /// An extension-owned entrypoint. The runner resolves `entrypoint` inside
    /// its own materialized copy of `extension_id` before executing `argv`.
    ExtensionEntrypoint {
        extension_id: String,
        entrypoint: String,
        /// The executable and argument list with the entrypoint removed.
        argv: Vec<String>,
        entrypoint_index: usize,
    },
}

impl DependencyInstallInvocation {
    /// Display a portable command without exposing the controller's extension path.
    pub fn display_argv(&self) -> Vec<String> {
        match self {
            Self::Argv { argv } => argv.clone(),
            Self::ExtensionEntrypoint {
                extension_id,
                entrypoint,
                argv,
                entrypoint_index,
            } => {
                let mut command = argv.clone();
                command.insert(
                    (*entrypoint_index).min(argv.len()),
                    format!("~/.config/homeboy/extensions/{extension_id}/{entrypoint}"),
                );
                command
            }
        }
    }
}

/// Detect dependency providers for a source path and return the install command
/// each would run, without executing any of them.
///
/// Reuses [`provider::resolve_dependency_providers_optional_with_control`] (the detection
/// behind `homeboy component deps install`) so a manifest detected by an existing provider
/// surfaces its install command here. A linked extension set that does not
/// provide dependency support is equivalent to no provider for this optional
/// planning surface; invalid explicit capability ownership still fails.
/// Providers whose install cannot be expressed as a standalone shell command
/// (component-script providers) are omitted. Returns an empty vector when no
/// provider detects the workspace.
///
/// The lockfile/manifest files are part of the synced snapshot (only built
/// dependency trees like `vendor/`/`node_modules/` are excluded), so detecting
/// against the controller-side source path yields the same providers the
/// materialized runner workspace exposes. Each provider root is recorded
/// relative to the source Git repository root, which the runner materializes.
pub fn dependency_install_plan(path: &Path) -> Result<Vec<DependencyInstallPlanStep>> {
    dependency_install_plan_for_component(path, None)
}

/// Plan dependency installs for a checkout whose component identity is already
/// known. `component_id` is the identity recorded at admission; when it is
/// present the worktree path is not re-scanned for a component.
pub fn dependency_install_plan_for_component(
    path: &Path,
    component_id: Option<&str>,
) -> Result<Vec<DependencyInstallPlanStep>> {
    let (component, resolved_path) =
        resolve_component_path(component_id, Some(&path.display().to_string()))?;
    let workspace = dependency_install_workspace_root(path)?;
    DependencyDiscovery::default().install_plan_at(&workspace, &resolved_path, &component)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static INSTALL_PLAN_RESOLUTIONS: std::cell::RefCell<std::collections::HashMap<PathBuf, usize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn dependency_install_plan_resolutions(path: &Path) -> usize {
    INSTALL_PLAN_RESOLUTIONS.with(|counts| counts.borrow().get(path).copied().unwrap_or(0))
}

impl DependencyDiscovery {
    /// Describe the provider plans at an already resolved dependency root.
    pub fn install_plan_at(
        &mut self,
        workspace: &Path,
        path: &Path,
        component: &Component,
    ) -> Result<Vec<DependencyInstallPlanStep>> {
        let control = CooperativeControl::unbounded();
        #[cfg(any(test, feature = "test-support"))]
        INSTALL_PLAN_RESOLUTIONS
            .with(|counts| *counts.borrow_mut().entry(path.to_path_buf()).or_default() += 1);
        let providers = match self.providers(component, path, &control) {
            Ok(providers) => providers,
            Err(error) => {
                if !crate::extension::resolve::has_linked_extension_for_capability(
                    component,
                    homeboy_extension_contract::ExtensionCapability::Deps,
                )? {
                    Vec::new()
                } else {
                    return Err(error);
                }
            }
        };
        let mut steps = Vec::new();
        let mut roots = HashSet::new();
        for provider in providers {
            for plan in provider.hydration_plans(component, path, &control)? {
                if !roots.insert((plan.install.cwd.clone(), plan.provider_id.clone())) {
                    continue;
                }
                steps.push(DependencyInstallPlanStep {
                    provider_id: plan.provider_id,
                    adapter_id: plan.adapter_id,
                    invocation: self.install_invocation(plan.install.argv())?,
                    workspace_relative_root: dependency_workspace_relative_root(
                        workspace,
                        &plan.install.cwd,
                    )?,
                    outputs: plan.outputs,
                    cache_key_files: plan
                        .cache_key_files
                        .iter()
                        .map(|file| file.strip_prefix(&plan.install.cwd).map(Path::to_path_buf))
                        .collect::<std::result::Result<_, _>>()
                        .unwrap_or_default(),
                    download_cache_env: plan.download_cache.map(|cache| cache.env),
                    after_restore: plan.after_restore.map(|command| command.argv()),
                });
            }
        }
        Ok(steps)
    }

    fn install_invocation(&mut self, argv: Vec<String>) -> Result<DependencyInstallInvocation> {
        for (entrypoint_index, value) in argv.iter().enumerate() {
            if let Some((extension_id, entrypoint)) =
                installed_extension_entrypoint(Path::new(value))
            {
                return Ok(extension_install_invocation(
                    argv,
                    entrypoint_index,
                    extension_id,
                    entrypoint,
                ));
            }
        }
        if !argv.iter().any(|value| Path::new(value).is_absolute()) {
            return Ok(DependencyInstallInvocation::Argv { argv });
        }
        if self.extension_roots.is_none() {
            self.extension_roots = Some(
                crate::extension::catalog::load_all_extensions()?
                    .into_iter()
                    .filter_map(|extension| {
                        Some((extension.id, PathBuf::from(extension.extension_path?)))
                    })
                    .collect(),
            );
        }
        for (id, root) in self.extension_roots.as_deref().unwrap_or_default() {
            for (entrypoint_index, value) in argv.iter().enumerate() {
                let path = Path::new(value);
                if !path.is_absolute() {
                    continue;
                }
                if let Ok(entrypoint) = path.strip_prefix(root) {
                    let entrypoint = entrypoint.to_string_lossy().to_string();
                    return Ok(extension_install_invocation(
                        argv,
                        entrypoint_index,
                        id.clone(),
                        entrypoint,
                    ));
                }
            }
        }
        Ok(DependencyInstallInvocation::Argv { argv })
    }
}

/// Return the repository root materialized by a runner for a source path.
/// Standalone, non-Git callers use the supplied path as their workspace.
pub fn dependency_install_workspace_root(path: &Path) -> Result<PathBuf> {
    let workspace = crate::git::get_git_root(&path.display().to_string())
        .map(PathBuf::from)
        .unwrap_or_else(|_| path.to_path_buf());
    workspace.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "canonicalize dependency workspace {}",
                workspace.display()
            )),
        )
    })
}

/// Resolve a provider plan step's declared root within a workspace. The plan is
/// allowed to address only its workspace or a normal child path; callers must
/// not turn a controller-provided root into an out-of-workspace runner cwd.
pub fn dependency_install_step_workspace_root(
    workspace: &Path,
    step: &DependencyInstallPlanStep,
) -> Result<PathBuf> {
    let root = Path::new(&step.workspace_relative_root);
    if root.is_absolute()
        || root.components().any(|component| {
            !matches!(
                component,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(Error::validation_invalid_argument(
            "dependency_install_plan.workspace_relative_root",
            "dependency install plan root must be relative to its workspace without traversal",
            Some(step.workspace_relative_root.clone()),
            None,
        ));
    }
    Ok(workspace.join(root))
}

/// A directory a declared workload operates in, relative to the dependency
/// workspace root, and the programs it runs there. Produced from a workload's
/// commands (for example a Cook's verify gates) to scope which dependency
/// installs it needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyScope {
    pub relative_dir: PathBuf,
    pub programs: std::collections::BTreeSet<String>,
}

/// Keep only the install steps a workload operating in `scopes` needs. A step
/// is needed when its root is inside (or is) a scope directory, or when its
/// root is an ancestor of a scope directory and that scope runs the step's
/// provider (a workspace-wide `pnpm install` serving `cd pkg && pnpm test`).
/// `None` means the workload gave no path signal: every step is kept.
pub fn select_dependency_install_steps_for_scopes(
    plan: Vec<DependencyInstallPlanStep>,
    scopes: Option<&[DependencyScope]>,
) -> Vec<DependencyInstallPlanStep> {
    let Some(scopes) = scopes else {
        return plan;
    };
    plan.into_iter()
        .filter(|step| {
            let root = Path::new(&step.workspace_relative_root);
            scopes.iter().any(|scope| {
                root.starts_with(&scope.relative_dir)
                    || (scope.relative_dir.starts_with(root)
                        && scope.programs.contains(&step.provider_id))
            })
        })
        .collect()
}

/// Resolve a declared provider output within its validated workspace root.
pub fn dependency_install_step_output_path(
    workspace: &Path,
    step: &DependencyInstallPlanStep,
    output: &DependencyInstallOutput,
) -> Result<PathBuf> {
    let path = Path::new(&output.path);
    if path.is_absolute()
        || path.components().any(|component| {
            !matches!(
                component,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(Error::validation_invalid_argument(
            "dependency_install_plan.outputs.path",
            "dependency install output must be relative to its provider root without traversal",
            Some(output.path.clone()),
            None,
        ));
    }
    Ok(dependency_install_step_workspace_root(workspace, step)?.join(path))
}

fn dependency_workspace_relative_root(workspace: &Path, root: &Path) -> Result<String> {
    let workspace = workspace.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "canonicalize dependency workspace {}",
                workspace.display()
            )),
        )
    })?;
    let root = root.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "canonicalize dependency provider root {}",
                root.display()
            )),
        )
    })?;
    let relative = root.strip_prefix(&workspace).map_err(|_| {
        Error::validation_invalid_argument(
            "dependency_install_plan.workspace_relative_root",
            "dependency provider root must remain inside the workspace",
            Some(root.display().to_string()),
            None,
        )
    })?;
    let step = DependencyInstallPlanStep {
        adapter_id: None,
        provider_id: String::new(),
        invocation: DependencyInstallInvocation::Argv { argv: Vec::new() },
        workspace_relative_root: relative.display().to_string(),
        outputs: Vec::new(),
        cache_key_files: Vec::new(),
        download_cache_env: None,
        after_restore: None,
    };
    dependency_install_step_workspace_root(&workspace, &step)?;
    Ok(step.workspace_relative_root)
}

fn installed_extension_entrypoint(path: &Path) -> Option<(String, String)> {
    let components = path.components().collect::<Vec<_>>();
    let marker = [".config", "homeboy", "extensions"];
    let marker_index = components.windows(marker.len()).position(|window| {
        window
            .iter()
            .zip(marker)
            .all(|(component, expected)| component.as_os_str() == expected)
    })?;
    let extension_id = components.get(marker_index + marker.len())?;
    let entrypoint = components.get(marker_index + marker.len() + 1..)?;
    if entrypoint.is_empty() {
        return None;
    }
    Some((
        extension_id.as_os_str().to_string_lossy().to_string(),
        entrypoint
            .iter()
            .map(|component| component.as_os_str())
            .collect::<PathBuf>()
            .to_string_lossy()
            .to_string(),
    ))
}

fn extension_install_invocation(
    mut argv: Vec<String>,
    entrypoint_index: usize,
    extension_id: String,
    entrypoint: String,
) -> DependencyInstallInvocation {
    argv.remove(entrypoint_index);
    DependencyInstallInvocation::ExtensionEntrypoint {
        extension_id,
        entrypoint,
        argv,
        entrypoint_index,
    }
}

fn rebuild_component(component: &Component, path: &Path) -> Result<DependencyCommandResult> {
    let mut build_component = component.clone();
    build_component.local_path = path.display().to_string();
    let (result, exit_code) =
        crate::component_build_provider::run_component_build(&build_component)?;
    let stdout = serde_json::to_string(&result).map_err(|e| {
        Error::internal_json(e.to_string(), Some("serialize deps rebuild".to_string()))
    })?;
    let command = vec![
        "homeboy".to_string(),
        "build".to_string(),
        component.id.clone(),
        "--path".to_string(),
        path.display().to_string(),
    ];

    if exit_code != 0 {
        return Err(Error::validation_invalid_argument(
            "rebuild",
            format!(
                "Dependency update rebuild failed for '{}' with status {}",
                component.id, exit_code
            ),
            Some(component.id.clone()),
            Some(vec![format!("Run manually: {}", command.join(" "))]),
        ));
    }

    Ok(DependencyCommandResult {
        command,
        skipped: false,
        status: Some(exit_code),
        stdout,
        stderr: String::new(),
    })
}

pub fn stack_status_value() -> Result<serde_json::Value> {
    serialize_dependency_output(stack_status()?, "serialize deps stack status")
}

/// Serialize [`stack_outdated`] together with its gate exit status so the CLI
/// resolves the release and the exit code in one pass.
///
/// A non-zero gate status carries a declared `failure` object naming the
/// behind/unresolvable edges, so the command envelope reports the gate cause
/// instead of an unnamed non-zero exit.
pub fn stack_outdated_value_with_exit_code(
    component: Option<&str>,
) -> Result<(serde_json::Value, i32)> {
    let status = stack_outdated(component)?;
    let exit_code = status.exit_code();
    let mut value = serialize_dependency_output(&status, "serialize deps stack outdated")?;
    if exit_code != 0 {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "failure".to_string(),
                serde_json::json!({
                    "code": "deps_stack_outdated.gate_failed",
                    "message": status.gate_failure_message(),
                }),
            );
        }
    }
    Ok((value, exit_code))
}

/// Serialize [`stack_refresh`] together with its gate exit status so the CLI
/// resolves the refresh and the exit code in one pass.
///
/// A non-zero gate status carries a declared `failure` object naming the
/// failed/unresolvable edges, so the command envelope reports the gate cause
/// instead of an unnamed non-zero exit.
pub fn stack_refresh_value_with_exit_code(
    component: Option<&str>,
    path: Option<&str>,
    dry_run: bool,
    install: bool,
) -> Result<(serde_json::Value, i32)> {
    let result = stack_refresh(component, path, dry_run, install)?;
    let exit_code = result.exit_code();
    let mut value = serialize_dependency_output(&result, "serialize deps stack refresh")?;
    if exit_code != 0 {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "failure".to_string(),
                serde_json::json!({
                    "code": "deps_stack_refresh.gate_failed",
                    "message": result.gate_failure_message(),
                }),
            );
        }
    }
    Ok((value, exit_code))
}

pub fn stack_plan_value(upstream: &str) -> Result<serde_json::Value> {
    serialize_dependency_output(stack_plan(upstream)?, "serialize deps stack plan")
}

pub fn stack_apply_value(
    upstream: &str,
    constraint: Option<&str>,
    dry_run: bool,
    install: bool,
    rebuild: bool,
) -> Result<serde_json::Value> {
    serialize_dependency_output(
        stack_apply(upstream, constraint, dry_run, install, rebuild)?,
        "serialize deps stack apply",
    )
}

fn serialize_dependency_output<T: Serialize>(value: T, context: &str) -> Result<serde_json::Value> {
    serde_json::to_value(value)
        .map_err(|e| Error::internal_json(e.to_string(), Some(context.to_string())))
}

/// Resolve a checkout component for a Cook phase. When `component_id` was
/// recorded at admission, the worktree path is not re-scanned for identity.
pub fn resolve_checkout_component(component_id: Option<&str>, path: &Path) -> Result<Component> {
    resolve_component_path(component_id, Some(&path.display().to_string()))
        .map(|(component, _)| component)
}

fn resolve_component_path(
    component_id: Option<&str>,
    path_override: Option<&str>,
) -> Result<(Component, PathBuf)> {
    let component = component::resolve_effective(component_id, path_override, None)?;
    let path = PathBuf::from(shellexpand::tilde(&component.local_path).as_ref());

    if !path.exists() {
        return Err(Error::validation_invalid_argument(
            "component_path",
            format!(
                "Component '{}' path does not exist: {}",
                component.id,
                path.display()
            ),
            Some(component.id.clone()),
            None,
        ));
    }

    Ok((component, path))
}

fn combine_provider_statuses(
    component: &Component,
    path: &Path,
    statuses: Vec<provider::ProviderDependencyStatus>,
) -> DependencyStatus {
    let package_manager = match statuses.as_slice() {
        [only] => only.package_manager.clone(),
        _ => statuses
            .iter()
            .map(|status| status.package_manager.as_str())
            .collect::<Vec<_>>()
            .join(","),
    };
    let packages = statuses
        .into_iter()
        .flat_map(|status| status.packages)
        .collect();

    DependencyStatus {
        component_id: component.id.clone(),
        component_path: path.display().to_string(),
        package_manager,
        packages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// #20474: an install that exits on a network errno is transient, and its
    /// network line explains it; any other exit failure stays permanent.
    #[test]
    fn network_exit_failure_is_transient_and_names_the_network_line() {
        let failed = |stderr: &str| {
            hydration_outcome(
                "workspace",
                ".",
                "npm".to_string(),
                vec!["npm".to_string(), "ci".to_string()],
                String::new(),
                "install exited with code Some(1): npm ci".to_string(),
                DependencyHydrationTermination::ExitFailure,
                DependencyHydrationStatus::Failed,
                Some(1),
                String::new(),
                stderr.to_string(),
            )
        };
        let network = failed(
            "npm warn deprecated glob@7.2.3: Old versions of glob are not supported\n\
             npm error code 1\n\
             npm error path /workspace\n\
             npm error command failed\n\
             npm error Error: connect ETIMEDOUT 66.6.42.251:443\n\
             npm error A complete log of this run can be found in: /tmp/log",
        );
        assert!(network.network_failure());
        assert!(network.is_transient());
        assert_eq!(
            network.failure_line(),
            Some((
                "stderr",
                "npm error Error: connect ETIMEDOUT 66.6.42.251:443"
            ))
        );

        let lockfile = failed(
            "npm warn deprecated glob@7.2.3: Old versions of glob are not supported\n\
             npm error code EUSAGE\n\
             npm error `npm ci` can only install with an existing package-lock.json",
        );
        assert!(!lockfile.is_transient());
        assert_eq!(
            lockfile.failure_line(),
            Some((
                "stderr",
                "npm error `npm ci` can only install with an existing package-lock.json"
            ))
        );
    }

    /// A long Yarn install closes on `Failed with errors in ...`, which only
    /// mentions errors. The lifecycle error it summarizes explains the exit,
    /// and the retained excerpt keeps that error's following lines (where
    /// Playwright prints its message) along with the closing lines.
    #[test]
    fn closing_summary_does_not_mask_the_install_error_it_summarizes() {
        let pkg = "➤ YN0000: │ @playwright/browser-firefox@npm:1.66.0 STDERR";
        let stdout = format!(
            "{progress}{pkg}     throw new Error(\"\\n\" + wrapInASCIIBox([\n\
             {pkg} Error: \n\
             {pkg} ╔═══╗\n\
             {pkg} ║ An active lockfile is found at: ║\n\
             {pkg} ║   /cache/playwright-browsers/__dirlock ║\n\
             {pkg} ╚═══╝\n\
             {pkg}     at Registry.install (/workspace/registry.js:1:1)\n\
             ➤ YN0009: │ @playwright/browser-firefox@npm:1.66.0 couldn't be built successfully (exit code 1)\n\
             {linking}➤ YN0000: └ Completed in 11m 40s\n\
             ➤ YN0000: · Failed with errors in 11m 46s\n",
            progress = "➤ YN0000: │ resolving and fetching packages\n".repeat(300),
            linking = "➤ YN0000: │ linking workspace package\n".repeat(50),
        );
        let failed = hydration_outcome(
            "workspace",
            ".",
            "yarn".to_string(),
            vec!["yarn".to_string(), "install".to_string()],
            String::new(),
            "install exited with code Some(1): yarn install".to_string(),
            DependencyHydrationTermination::ExitFailure,
            DependencyHydrationStatus::Failed,
            Some(1),
            stdout.clone(),
            String::new(),
        );
        assert_eq!(
            failed.failure_line(),
            Some(("stdout", format!("{pkg} Error:").as_str()))
        );

        let excerpt = failure_output_excerpt(&stdout);
        assert!(
            excerpt.contains("An active lockfile is found at:"),
            "{excerpt}"
        );
        assert!(
            excerpt.contains("/cache/playwright-browsers/__dirlock"),
            "{excerpt}"
        );
        assert!(
            excerpt.ends_with("Failed with errors in 11m 46s"),
            "{excerpt}"
        );
        assert!(excerpt.starts_with('…'), "{excerpt}");
        assert!(!excerpt.contains("resolving and fetching"), "{excerpt}");
        assert!(excerpt.len() < stdout.len() / 4, "{excerpt}");
    }

    fn write_builtin_dependency_adapters(home: &Path) {
        let root = home.join(".config/homeboy/extensions/dependency-adapters");
        std::fs::create_dir_all(root.join("examples")).expect("adapter directory");
        std::fs::write(
            root.join("index.json"),
            r#"{
                "schema":"homeboy-extension/dependency-adapter-index/v1",
                "manifests":[
                    {"id":"nodejs-package-managers","ecosystem":"nodejs","path":"examples/nodejs.json"},
                    {"id":"composer-package-manager","ecosystem":"php","path":"examples/composer.json"}
                ]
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
                "lockfile_priority":["pnpm-lock.yaml","yarn.lock","npm-shrinkwrap.json","package-lock.json"],
                "package_managers":[
                    {"id":"pnpm","selection":{"priority":1,"files":["pnpm-lock.yaml"]},"commands":{"install":{"command":"pnpm install --frozen-lockfile"}},"package_identity":{"manifest":"package.json","name":"name","dependencies":["dependencies","devDependencies","peerDependencies","optionalDependencies"]},"outputs":[{"path":"node_modules","kind":"directory"}]},
                    {"id":"yarn","selection":{"priority":2,"files":["yarn.lock"]},"commands":{"install":{"command":"yarn install --frozen-lockfile"}},"package_identity":{"manifest":"package.json","name":"name","dependencies":["dependencies","devDependencies","peerDependencies","optionalDependencies"]},"outputs":[{"path":"node_modules","kind":"directory"}]},
                    {"id":"npm","after_restore_scripts":["postinstall"],"selection":{"priority":3,"files":["package-lock.json"],"default":true},"commands":{"install":{"command":"npm ci"}},"package_identity":{"manifest":"package.json","name":"name","dependencies":["dependencies","devDependencies","peerDependencies","optionalDependencies"]},"outputs":[{"path":"node_modules","kind":"directory"}]}
                ]
            }"#,
        )
        .expect("node adapter");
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

    /// A checkout whose homeboy.json declares a different ID than the admitted
    /// one still resolves its own component for hydration (#20167).
    #[test]
    fn hydration_resolves_the_path_owned_component_when_the_admitted_id_differs() {
        crate::test_support::with_isolated_home(|_| {
            let checkout = tempfile::tempdir().expect("checkout");
            std::fs::write(
                checkout.path().join("homeboy.json"),
                r#"{"id":"repo-monorepo"}"#,
            )
            .expect("homeboy.json");
            let resolved = resolve_dependency_hydration_component(
                checkout.path(),
                "fixture",
                ".",
                &DependencyHydrationPolicy::default(),
                Some("repo"),
            )
            .expect("resolution");
            match resolved {
                DependencyHydrationComponent::Resolved(component) => {
                    assert_eq!(component.id, "repo-monorepo")
                }
                _ => panic!("the checkout's own component must resolve"),
            }
        });
    }

    /// The extension provider receives its effective settings and the
    /// consumer path whether or not a lockfile also matches a builtin adapter.
    #[test]
    fn extension_hydration_receives_effective_settings_and_consumer_path() {
        for with_package_lock in [false, true] {
            check_extension_hydration_settings(with_package_lock);
        }
    }

    fn check_extension_hydration_settings(with_package_lock: bool) {
        crate::test_support::with_isolated_home(|home| {
            crate::extension::component_script::register_component_script_runner();
            let root = tempfile::tempdir().unwrap();
            let consumer = root.path().join("packages/consumer");
            std::fs::create_dir_all(&consumer).unwrap();
            if with_package_lock {
                write_builtin_dependency_adapters(home.path());
                std::fs::write(
                    consumer.join("package.json"),
                    r#"{"name":"consumer","dependencies":{"fixture":"1.0.0"}}"#,
                )
                .unwrap();
                std::fs::write(consumer.join("package-lock.json"), "{}").unwrap();
            }
            let extension = home.path().join(".config/homeboy/extensions/fixture-deps");
            std::fs::create_dir_all(&extension).unwrap();
            std::fs::write(
                extension.join("fixture-deps.json"),
                r#"{
                "name":"Fixture Deps", "version":"1.0.0",
                "provides":{"discovery_markers":[{"all":["homeboy.json"]}]},
                "settings":[
                    {"id":"default_only","type":"string","label":"Default","default":"manifest"},
                    {"id":"overridden","type":"string","label":"Override","default":"default"}
                ],
                "deps":{"extension_script":"deps.sh"}
            }"#,
            )
            .unwrap();
            homeboy_test_support::write_executable(extension.join("deps.sh"), r#"#!/bin/sh
case "$1" in
  status) printf '{"package_manager":"fixture","packages":[]}' ;;
  install-command) printf '{"command":["/bin/sh","-c","printf %%s \\"$HOMEBOY_SETTINGS_JSON\\" > settings.json; printf %%s \\"$HOMEBOY_COMPONENT_PATH\\" > component-path; printf %%s \\"$KEPT:$REMOVED:$PWD\\" > policy-env"]}' ;;
  *) exit 64 ;;
esac
"#, 0o755).unwrap();
            std::fs::write(
                consumer.join("homeboy.json"),
                r#"{
                "id":"fixture", "extensions":{"fixture-deps":{"settings":{
                    "overridden":"component", "local_workspace_dependencies":["../sibling"]
                }}}
            }"#,
            )
            .unwrap();
            let policy = DependencyHydrationPolicy::default();
            let outcomes =
                hydrate_declared_dependencies(&consumer, "fixture", ".", &policy).unwrap();
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].provider_id, "fixture");
            assert_eq!(
                outcomes[0].status,
                DependencyHydrationStatus::Succeeded,
                "{outcomes:?}"
            );
            let expected = serde_json::json!({
                "default_only":"manifest", "overridden":"component",
                "local_workspace_dependencies":["../sibling"]
            });
            let check_context = |cwd: &Path| {
                let settings: serde_json::Value = serde_json::from_str(
                    &std::fs::read_to_string(cwd.join("settings.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(settings, expected);
                assert_eq!(
                    std::fs::read_to_string(cwd.join("component-path")).unwrap(),
                    consumer.display().to_string()
                );
            };
            check_context(&consumer);

            // Exercise the same provider environment with a hoisted install cwd,
            // and verify it survives explicit environment policy operations.
            let component =
                component::resolve_effective(None, Some(&consumer.display().to_string()), None)
                    .unwrap();
            let providers = provider::resolve_dependency_providers(&component, &consumer).unwrap();
            let provider = providers
                .iter()
                .find(|p| matches!(p, provider::DependencyProvider::Extension(_)))
                .unwrap();
            let environment = provider
                .hydration_environment(&component, &consumer)
                .unwrap();
            let mut plan = provider
                .hydration_plans(&component, &consumer, &CooperativeControl::unbounded())
                .map(|plans| plans.into_iter().next())
                .unwrap()
                .unwrap();
            plan.install.cwd = root.path().to_path_buf();
            for clear in [false, true] {
                let mut policy = DependencyHydrationPolicy::default();
                policy.environment.clear = clear;
                policy.environment.remove = vec!["REMOVED".into(), "HOMEBOY_COMPONENT_PATH".into()];
                policy.environment.set = vec![
                    ("KEPT".into(), "set-value".into()),
                    ("HOMEBOY_SETTINGS_JSON".into(), "wrong".into()),
                ]
                .into_iter()
                .collect();
                let execution = run_hydration_command(
                    &plan.install,
                    "fixture",
                    "installing",
                    &environment,
                    &HydrationSecrets::default(),
                    &policy,
                    Instant::now() + policy.timeout,
                );
                assert_eq!(execution.exit_code, Some(0), "{}", execution.stderr);
                check_context(root.path());
                assert_eq!(
                    std::fs::read_to_string(root.path().join("policy-env")).unwrap(),
                    format!("set-value::{}", root.path().display())
                );
            }
        });
    }

    #[test]
    fn extension_install_uses_the_adapters_download_cache() {
        crate::test_support::with_isolated_home(|home| {
            crate::extension::component_script::register_component_script_runner();
            write_builtin_dependency_adapters(home.path());
            let extensions = home.path().join(".config/homeboy/extensions");
            std::fs::write(
                extensions.join("dependency-adapters/examples/nodejs.json"),
                include_str!("../../../extensions/dependency-adapters/examples/nodejs.json"),
            )
            .unwrap();
            let extension = extensions.join("fixture-deps");
            std::fs::create_dir(&extension).unwrap();
            std::fs::write(
                extension.join("fixture-deps.json"),
                r#"{"name":"Fixture Deps","version":"1.0.0","deps":{"extension_script":"deps.sh"}}"#,
            )
            .unwrap();
            homeboy_test_support::write_executable(
                extension.join("deps.sh"),
                r#"#!/bin/sh
case "$1" in
    status)
        manager=pnpm
        [ ! -f "$HOMEBOY_COMPONENT_PATH/package-lock.json" ] || manager=npm
        printf '{"package_manager":"%s","packages":[]}' "$manager"
        ;;
    install-command)
        cache=
        [ ! -f "$HOMEBOY_COMPONENT_PATH/script-cache" ] || cache=',"download_cache":{"env":"SCRIPT_CACHE"}'
        printf '{"command":["sh","%s","install"],"use_adapter_layout":true%s}' "$0" "$cache"
        ;;
    install)
        mkdir -p node_modules
        env > node_modules/observed-env
        ;;
    *) exit 64 ;;
esac
"#,
                0o755,
            )
            .unwrap();
            let shared = crate::engine::temp::runtime_tmp_root().unwrap();
            let pnpm_store = shared
                .join("cache-dependency-download-706e706d")
                .display()
                .to_string();
            for (case, (lockfile, script_cache, overrides, expected)) in [
                (
                    "pnpm-lock.yaml",
                    false,
                    BTreeMap::new(),
                    BTreeMap::from([
                        ("npm_config_store_dir", pnpm_store.as_str()),
                        ("pnpm_config_store_dir", pnpm_store.as_str()),
                        ("npm_config_package_import_method", "copy"),
                        ("pnpm_config_package_import_method", "copy"),
                    ]),
                ),
                (
                    "pnpm-lock.yaml",
                    false,
                    BTreeMap::from([
                        ("pnpm_config_store_dir".into(), "/gate/store".into()),
                        ("npm_config_package_import_method".into(), "clone".into()),
                    ]),
                    BTreeMap::from([
                        ("npm_config_store_dir", pnpm_store.as_str()),
                        ("pnpm_config_store_dir", "/gate/store"),
                        ("npm_config_package_import_method", "clone"),
                        ("pnpm_config_package_import_method", "copy"),
                    ]),
                ),
                (
                    "pnpm-lock.yaml",
                    true,
                    BTreeMap::new(),
                    BTreeMap::from([("SCRIPT_CACHE", pnpm_store.as_str())]),
                ),
                (
                    "package-lock.json",
                    false,
                    BTreeMap::from([("npm_config_cache".into(), "~/.npm".into())]),
                    BTreeMap::from([("npm_config_cache", "~/.npm")]),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let project = tempfile::tempdir().unwrap();
                let path = project.path();
                std::fs::write(
                    path.join("homeboy.json"),
                    r#"{"id":"fixture","extensions":{"fixture-deps":{}}}"#,
                )
                .unwrap();
                std::fs::write(path.join("package.json"), r#"{"name":"fixture"}"#).unwrap();
                // Give each case a distinct key so it measures the install environment.
                std::fs::write(path.join(lockfile), format!(r#"{{"fixture":{case}}}"#)).unwrap();
                if lockfile == "pnpm-lock.yaml" {
                    std::fs::write(path.join("pnpm-workspace.yaml"), "packages: []").unwrap();
                }
                if script_cache {
                    std::fs::write(path.join("script-cache"), "").unwrap();
                }
                let policy = DependencyHydrationPolicy {
                    environment: DependencyHydrationEnvironment {
                        isolate_download_cache: true,
                        clear: true,
                        set: overrides,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let outcomes = hydrate_declared_dependencies(path, "fixture", ".", &policy)
                    .expect("isolated hydration");
                let [outcome] = outcomes.as_slice() else {
                    panic!("expected one extension install, got {outcomes:?}");
                };
                assert_eq!(
                    outcome.status,
                    DependencyHydrationStatus::Succeeded,
                    "{outcome:?}"
                );
                let observed =
                    std::fs::read_to_string(path.join("node_modules/observed-env")).unwrap();
                let observed: BTreeMap<_, _> = observed
                    .lines()
                    .filter_map(|line| line.split_once('='))
                    .collect();
                for name in [
                    "npm_config_store_dir",
                    "pnpm_config_store_dir",
                    "npm_config_package_import_method",
                    "pnpm_config_package_import_method",
                    "SCRIPT_CACHE",
                    "npm_config_cache",
                ] {
                    assert_eq!(
                        observed.get(name),
                        expected.get(name),
                        "install env: {name}"
                    );
                }
                assert_eq!(
                    outcome
                        .download_cache
                        .iter()
                        .map(|(name, value)| (name.as_str(), value.as_str()))
                        .collect::<BTreeMap<_, _>>(),
                    expected,
                );
            }
            assert!(Path::new(&pnpm_store).is_dir());
        });
    }

    #[cfg(unix)]
    #[test]
    fn dependency_download_stores_are_leased_shared_caches() {
        use crate::engine::temp::{cleanup_runtime_tmp_bounded, RuntimeTempCleanupOptions};
        use std::fs;
        use std::sync::atomic::{AtomicBool, Ordering};

        crate::test_support::with_isolated_home(|home| {
            let adapters = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
            fs::create_dir_all(&adapters).unwrap();
            fs::write(adapters.join("index.json"), r#"{"schema":"homeboy-extension/dependency-adapter-index/v1","manifests":[{"id":"fixture","ecosystem":"fixture","path":"fixture.json"}]}"#).unwrap();
            fs::write(adapters.join("fixture.json"), r#"{"schema":"homeboy-extension/dependency-adapter-manifest/v1","id":"fixture","version":1,"ecosystem":"fixture","project_signals":{"root_files":["project.json"]},"package_managers":[{"id":"fixture.v1_test","download_cache":{"env":"FIXTURE_CACHE"},"selection":{"priority":1,"files":["project.json"],"search":"upward"},"commands":{"install":{"command":"set -eu; printf '%s' \"$FIXTURE_CACHE\" > cache-path; if test -f hold-install; then while ! test -f release-install; do sleep 0.02; done; test -f \"$FIXTURE_CACHE/payload\"; else touch \"$FIXTURE_CACHE/payload\"; fi"}}}]}"#).unwrap();
            let first = tempfile::tempdir().unwrap();
            let second = tempfile::tempdir().unwrap();
            for project in [&first, &second] {
                fs::write(project.path().join("homeboy.json"), r#"{"id":"fixture"}"#).unwrap();
                fs::write(project.path().join("project.json"), "{}").unwrap();
            }
            fs::write(second.path().join("hold-install"), "").unwrap();
            let policy = DependencyHydrationPolicy {
                timeout: Duration::from_secs(30),
                heartbeat_interval: Duration::from_millis(25),
                environment: DependencyHydrationEnvironment {
                    isolate_download_cache: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let hydrate = |root: &Path, policy: &DependencyHydrationPolicy| {
                let outcomes = hydrate_declared_dependencies(root, "fixture", ".", policy).unwrap();
                assert_eq!(outcomes.len(), 1, "{outcomes:?}");
                let outcome = &outcomes[0];
                assert_eq!(
                    outcome.status,
                    DependencyHydrationStatus::Succeeded,
                    "{outcome:?}"
                );
                PathBuf::from(&outcome.download_cache["FIXTURE_CACHE"])
            };
            let store = hydrate(first.path(), &policy);
            let cleanup = || {
                cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
                    apply: true,
                    older_than_days: 7,
                    managed_older_than_days: None,
                    prefix: Some("cache-dependency-download-"),
                    limit: usize::MAX,
                    run_max_bytes: u64::MAX,
                    run_max_count: usize::MAX,
                    cursor: None,
                    deadline: None,
                })
                .unwrap()
            };
            let cleanup = Arc::new(cleanup);
            let checked = Arc::new(AtomicBool::new(false));
            let second_path = second.path().to_path_buf();
            let during_install = {
                let (store, cleanup, checked) =
                    (store.clone(), Arc::clone(&cleanup), Arc::clone(&checked));
                Arc::new(move |_: &DependencyHydrationProgress| {
                    if !second_path.join("cache-path").is_file()
                        || checked.swap(true, Ordering::Relaxed)
                    {
                        return;
                    }
                    fs::File::open(store.join(".homeboy-run-owner-v1.json"))
                        .unwrap()
                        .set_modified(
                            std::time::SystemTime::now() - Duration::from_secs(8 * 86_400),
                        )
                        .unwrap();
                    let report = cleanup();
                    let row = report
                        .rows
                        .iter()
                        .find(|row| Path::new(&row.path) == store)
                        .unwrap();
                    assert!(row.reason.contains("cache is in use"), "{}", row.reason);
                    assert!(store.is_dir());
                    fs::write(second_path.join("release-install"), "").unwrap();
                })
            };
            assert_eq!(
                hydrate(
                    second.path(),
                    &DependencyHydrationPolicy {
                        on_progress: during_install,
                        ..policy
                    }
                ),
                store
            );
            assert!(checked.load(Ordering::Relaxed));
            let report = cleanup();
            assert!(report
                .rows
                .iter()
                .any(|row| Path::new(&row.path) == store && row.action == "removed"));
            assert!(!store.exists());
        });
    }

    #[test]
    fn extension_asset_install_paths_become_portable_invocations() {
        crate::test_support::with_isolated_home(|home| {
            let extension_id = "fixture-runtime";
            let extension_root = home
                .path()
                .join(".config/homeboy/extensions")
                .join(extension_id);
            std::fs::create_dir_all(extension_root.join("scripts")).expect("extension root");
            std::fs::write(
                extension_root.join(format!("{extension_id}.json")),
                r#"{"name":"Fixture runtime","version":"1.0.0"}"#,
            )
            .expect("extension manifest");

            // An installed extension in the active home, and a configured asset
            // path from a foreign controller home, both stay portable.
            for (program, script) in [
                (
                    "sh",
                    extension_root
                        .join("scripts/install.sh")
                        .display()
                        .to_string(),
                ),
                (
                    "bash",
                    "/controller/home/.config/homeboy/extensions/fixture-runtime/scripts/install.sh"
                        .to_string(),
                ),
            ] {
                let invocation = DependencyDiscovery::default().install_invocation(vec![
                    program.to_string(),
                    script,
                    "install".to_string(),
                ])
                .expect("portable invocation");

                assert_eq!(
                    invocation,
                    DependencyInstallInvocation::ExtensionEntrypoint {
                        extension_id: extension_id.to_string(),
                        entrypoint: "scripts/install.sh".to_string(),
                        argv: vec![program.to_string(), "install".to_string()],
                        entrypoint_index: 1,
                    }
                );
            }
        });
    }

    #[test]
    fn dependency_install_plan_skips_linked_extensions_without_deps_support() {
        crate::test_support::with_isolated_home(|home| {
            let project = tempfile::tempdir().expect("project tempdir");
            let extension_id = "fixture-non-deps";
            let extension_dir = home
                .path()
                .join(".config/homeboy/extensions")
                .join(extension_id);
            std::fs::create_dir_all(&extension_dir).expect("extension dir");
            std::fs::write(
                extension_dir.join(format!("{extension_id}.json")),
                r#"{"name":"Fixture non-deps","version":"1.0.0"}"#,
            )
            .expect("extension manifest");
            std::fs::write(
                project.path().join("homeboy.json"),
                format!(
                    r#"{{"id":"fixture","local_path":"{}","extensions":{{"{extension_id}":{{}}}}}}"#,
                    project.path().display()
                ),
            )
            .expect("component manifest");

            let plan = dependency_install_plan(project.path())
                .expect("unrelated linked extensions do not require dependency hydration");

            assert!(plan.is_empty());
        });
    }

    /// #15364: a pnpm workspace on a host without pnpm is reported before any
    /// provider attempt; a host that has the program reports nothing.
    #[test]
    fn missing_dependency_tools_reports_an_uninstalled_package_manager() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            let project = tempfile::tempdir().expect("node project");
            std::fs::write(
                project.path().join("package.json"),
                r#"{"name":"fixture","dependencies":{"fixture-dependency":"1.0.0"}}"#,
            )
            .expect("package");
            std::fs::write(project.path().join("pnpm-lock.yaml"), "").expect("lockfile");

            // PATH holds only a shell, so the adapter's `sh -c` interpreter
            // resolves and only the package manager itself is missing.
            let bin = tempfile::tempdir().expect("bin dir");
            #[cfg(unix)]
            std::os::unix::fs::symlink("/bin/sh", bin.path().join("sh")).expect("sh on PATH");
            let previous_path = std::env::var_os("PATH");
            std::env::set_var("PATH", bin.path());
            let missing = missing_dependency_tools(&Component::default(), project.path(), ".").0;

            let pnpm = bin.path().join("pnpm");
            homeboy_test_support::write_executable(&pnpm, "#!/bin/sh\n", 0o755).expect("fake pnpm");

            let available = missing_dependency_tools(&Component::default(), project.path(), ".").0;
            match previous_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }

            assert_eq!(missing.len(), 1, "{missing:?}");
            assert_eq!(missing[0].provider_id, "pnpm");
            assert_eq!(missing[0].program, "pnpm");
            assert_eq!(missing[0].package_root, ".");
            assert!(missing[0]
                .install_command
                .iter()
                .any(|part| part.contains("pnpm install")));
            assert!(available.is_empty(), "{available:?}");
        });
    }

    /// #19826: a host package manager that does not satisfy the version the
    /// package root declares is reported, from the first of
    /// `devEngines.packageManager`, `packageManager`, `engines.<program>`.
    #[test]
    fn missing_dependency_tools_reports_an_unsatisfied_package_manager_version() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            let bin = tempfile::tempdir().expect("bin dir");
            #[cfg(unix)]
            std::os::unix::fs::symlink("/bin/sh", bin.path().join("sh")).expect("sh on PATH");
            homeboy_test_support::write_executable(
                &bin.path().join("pnpm"),
                "#!/bin/sh\nif test -f package.json; then\n  echo 'Invalid package manager specification in package.json (pnpm@^12.22.0); expected a semver version' >&2\n  exit 1\nfi\necho 1.2.3\n",
                0o755,
            )
            .expect("fake pnpm");
            let previous_path = std::env::var_os("PATH");
            std::env::set_var("PATH", bin.path());

            // (package.json declarations, expected (declared, declared_in)).
            let cases: &[(&str, Option<(&str, &str)>)] = &[
                (
                    r#""devEngines":{"packageManager":{"name":"pnpm","version":"^1.0.0"}}"#,
                    None,
                ),
                (
                    r#""devEngines":{"packageManager":{"name":"pnpm","version":"^99.0.0"}}"#,
                    Some(("^99.0.0", "package.json devEngines.packageManager")),
                ),
                (
                    r#""devEngines":{"packageManager":{"name":"pnpm","version":"^12.22.0"}}"#,
                    Some(("^12.22.0", "package.json devEngines.packageManager")),
                ),
                (r#""engines":{"node":">=20"}"#, None),
                (
                    r#""devEngines":{"packageManager":[{"name":"npm","version":"^1.0.0"},{"name":"pnpm","version":">= 99 <100"}]},"packageManager":"pnpm@1.2.3","engines":{"pnpm":"^1"}"#,
                    Some((">= 99 <100", "package.json devEngines.packageManager")),
                ),
                (
                    r#""packageManager":"pnpm@99.0.0+sha512.abc","engines":{"pnpm":"^1"}"#,
                    Some(("99.0.0", "package.json packageManager")),
                ),
                (
                    r#""engines":{"pnpm":"^98 || ^99"}"#,
                    Some(("^98 || ^99", "package.json engines.pnpm")),
                ),
                (r#""engines":{"pnpm":"latest"}"#, None),
            ];
            let results = cases
                .iter()
                .map(|(declarations, _)| {
                    let project = tempfile::tempdir().expect("node project");
                    std::fs::write(
                        project.path().join("package.json"),
                        format!(
                            r#"{{"name":"fixture","dependencies":{{"fixture-dependency":"1.0.0"}},{declarations}}}"#
                        ),
                    )
                    .expect("package");
                    std::fs::write(project.path().join("pnpm-lock.yaml"), "").expect("lockfile");
                    missing_dependency_tools(&Component::default(), project.path(), ".").0
                })
                .collect::<Vec<_>>();
            match previous_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }

            for ((declarations, expected), findings) in cases.iter().zip(results) {
                let mismatches = findings
                    .iter()
                    .map(|finding| {
                        assert_eq!(finding.program, "pnpm", "{declarations}");
                        let mismatch = finding.version_mismatch.as_ref().expect("installed");
                        assert_eq!(mismatch.found.as_deref(), Some("1.2.3"));
                        (mismatch.declared.as_str(), mismatch.declared_in.as_str())
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    mismatches,
                    expected.iter().copied().collect::<Vec<_>>(),
                    "{declarations}"
                );
            }
        });
    }

    #[test]
    fn pnpm_install_tolerates_package_manager_ranges_without_ignoring_exact_pins() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            for (version, is_range) in [("^12.22.0", true), ("12.22.0+sha512.abc", false)] {
                let package = tempfile::tempdir().unwrap();
                let root = package.path();
                std::fs::write(
                    root.join("package.json"),
                    format!(
                        r#"{{"name":"fixture","packageManager":"pnpm@{version}","dependencies":{{"dep":"1.0.0"}}}}"#
                    ),
                )
                .unwrap();
                std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
                let plan = dependency_install_plan(root).unwrap();
                let [step] = plan.as_slice() else {
                    panic!("expected one pnpm step: {plan:?}");
                };
                let DependencyInstallInvocation::Argv { argv } = &step.invocation else {
                    panic!("expected portable argv");
                };
                let (program, args) = argv.split_first().unwrap();
                assert_eq!(
                    tool_preflight::required_program(program, args).as_deref(),
                    Some("pnpm")
                );
                let prefix = if is_range {
                    tool_preflight::PNPM_RANGE_COREPACK_OVERRIDE
                } else {
                    ""
                };
                assert_eq!(argv[2], format!("{prefix}pnpm install --frozen-lockfile"));
            }
        });
    }

    /// `npm ci` runs the root `prepare` script, which commonly builds the
    /// workspace packages that tests import (`dist/`). A workspace hydrated
    /// from the lockfile output cache must end up with the same build output
    /// as one that installed, or every gate after a cache hit runs against an
    /// unbuilt tree.
    #[test]
    fn npm_cache_restore_replays_the_root_prepare_build_the_install_ran() {
        crate::test_support::with_isolated_home(|_| {
            let bin = tempfile::tempdir().expect("bin dir");
            let installs = bin.path().join("installs");
            homeboy_test_support::write_executable(
                bin.path().join("npm"),
                &format!(
                    "#!/bin/sh\nif test \"$1\" = --version; then echo 10.0.0; exit 0; fi\nif test \"$1 $2\" = 'run prepare'; then echo prepare >> {}.scripts; mkdir -p dist && echo built > dist/index.js; exit 0; fi\nif test \"$1\" = run; then echo \"$2\" >> {}.scripts; test \"$2\" = postinstall; exit; fi\nmkdir -p node_modules && echo dep > node_modules/dep && echo install >> {}\nmkdir -p dist && echo built > dist/index.js\n",
                    installs.display(),
                    installs.display(),
                    installs.display()
                ),
                0o755,
            )
            .expect("fake npm");
            let mut policy = hydration_policy(
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(Vec::new())),
            );
            policy.environment.set.insert(
                "PATH".to_string(),
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let adapter: serde_json::Value = serde_json::from_str(include_str!(
                "../../../extensions/nodejs/dependency-adapters/examples/nodejs.json"
            ))
            .unwrap();
            let hydrate = || {
                let workspace = tempfile::tempdir().expect("workspace");
                std::fs::write(
                    workspace.path().join("homeboy.json"),
                    serde_json::json!({"id": "fixture", "deps": adapter}).to_string(),
                )
                .unwrap();
                std::fs::write(
                    workspace.path().join("package.json"),
                    r#"{"name":"fixture","scripts":{"postinstall":"node patch.mjs","prepare":"tsc -b"},"dependencies":{"dep":"1.0.0"}}"#,
                )
                .unwrap();
                std::fs::write(workspace.path().join("package-lock.json"), "lock").unwrap();
                let outcome =
                    hydrate_declared_dependencies(workspace.path(), "fixture", ".", &policy)
                        .expect("hydration")
                        .remove(0);
                (outcome.status, outcome.reason, workspace)
            };

            let (status, reason, _) = hydrate();
            assert_eq!(status, DependencyHydrationStatus::Succeeded, "{reason}");
            let (status, reason, workspace) = hydrate();
            assert_eq!(status, DependencyHydrationStatus::Reused, "{reason}");
            assert_eq!(reason, "lockfile_output_cache_hit");
            assert_eq!(
                std::fs::read_to_string(&installs).unwrap().lines().count(),
                1,
                "the second workspace restored instead of installing"
            );
            assert_eq!(
                std::fs::read_to_string(workspace.path().join("dist/index.js")).ok(),
                Some("built\n".to_string()),
                "the restored workspace has the build output `npm ci` would have produced"
            );
            assert_eq!(
                std::fs::read_to_string(format!("{}.scripts", installs.display())).unwrap(),
                "postinstall\nprepare\n",
                "the restore replays the root lifecycle in install order"
            );
        });
    }

    fn composer_fixture(root: &Path, locked: bool) {
        let adapter: serde_json::Value = serde_json::from_str(include_str!(
            "../../../extensions/dependency-adapters/examples/composer.json"
        ))
        .unwrap();
        std::fs::write(
            root.join("homeboy.json"),
            serde_json::json!({"id": "fixture", "deps": adapter}).to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("composer.json"),
            r#"{"require":{"fixture/dep":"1.0.0"}}"#,
        )
        .unwrap();
        if locked {
            std::fs::write(root.join("composer.lock"), r#"{"packages":[]}"#).unwrap();
        }
    }

    fn install_composer_stub(bin: &Path) -> crate::test_support::EnvVarGuard {
        homeboy_test_support::write_executable(
            bin.join("composer"),
            r#"#!/bin/sh
set -eu
if [ "$*" = --version ]; then echo 'Composer version 2.8.0'; exit 0; fi
test "$*" = install
if [ -f vendor/autoload.php ]; then
    test -f composer.lock
    echo replay >> invocations
    test ! -f fail-replay || exit 7
else
    echo install >> invocations
    mkdir -p vendor/composer
    touch vendor/autoload.php
fi
pwd -P > vendor/composer/installed.php
"#,
            0o755,
        )
        .unwrap();
        homeboy_test_support::write_executable(bin.join("php"), "#!/bin/sh\necho PHP 8.4\n", 0o755)
            .unwrap();
        crate::test_support::EnvVarGuard::set(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(
                    &std::env::var_os("PATH").unwrap_or_default(),
                )),
            )
            .unwrap(),
        )
    }

    #[test]
    fn composer_restore_replays_its_install() {
        crate::test_support::with_isolated_home(|home| {
            let _path = install_composer_stub(home.path());
            for (locked, fail, expected_status, invocations) in [
                (
                    true,
                    false,
                    DependencyHydrationStatus::Succeeded,
                    "install\n",
                ),
                (true, false, DependencyHydrationStatus::Reused, "replay\n"),
                (true, true, DependencyHydrationStatus::Failed, "replay\n"),
                (
                    false,
                    false,
                    DependencyHydrationStatus::Succeeded,
                    "install\n",
                ),
            ] {
                let workspace = tempfile::tempdir().unwrap();
                let root = workspace.path();
                composer_fixture(root, locked);
                let plan = dependency_install_plan(root).unwrap();
                assert_eq!(
                    plan[0].after_restore,
                    locked.then(|| plan[0].invocation.display_argv())
                );
                if fail {
                    std::fs::write(root.join("fail-replay"), "").unwrap();
                }
                let outcome = hydrate_declared_dependencies(
                    root,
                    "fixture",
                    ".",
                    &DependencyHydrationPolicy::default(),
                )
                .unwrap()
                .remove(0);
                assert_eq!(outcome.status, expected_status, "{}", outcome.reason);
                assert_eq!(
                    std::fs::read_to_string(root.join("invocations")).unwrap(),
                    invocations
                );
                if fail {
                    assert_eq!(outcome.exit_code, Some(7));
                } else {
                    assert_eq!(
                        std::fs::read_to_string(root.join("vendor/composer/installed.php"))
                            .unwrap()
                            .trim(),
                        root.canonicalize().unwrap().to_str().unwrap()
                    );
                }
            }
        });
    }

    #[test]
    fn composer_checkout_reuse_refreshes_the_copied_vendor() {
        crate::test_support::with_isolated_home(|home| {
            let _path = install_composer_stub(home.path());
            let candidate = tempfile::tempdir().unwrap();
            let comparison = tempfile::tempdir().unwrap();
            for root in [candidate.path(), comparison.path()] {
                composer_fixture(root, true);
            }
            std::fs::create_dir_all(candidate.path().join("vendor/composer")).unwrap();
            std::fs::write(
                candidate.path().join("vendor/autoload.php"),
                "candidate output",
            )
            .unwrap();
            let metadata = "vendor/composer/installed.php";
            std::fs::write(candidate.path().join(metadata), "candidate metadata").unwrap();
            let component = resolve_checkout_component(None, comparison.path()).unwrap();
            let outcome =
                hydrate_comparison_dependencies(&component, comparison.path(), candidate.path())
                    .unwrap()
                    .remove(0);
            assert_eq!(outcome.status, DependencyHydrationStatus::Reused);
            assert_eq!(outcome.reason, "matching_candidate_install");
            assert_eq!(
                std::fs::read_to_string(comparison.path().join("vendor/autoload.php")).unwrap(),
                "candidate output"
            );
            assert_eq!(
                std::fs::read_to_string(comparison.path().join("invocations")).unwrap(),
                "replay\n"
            );
            assert_eq!(
                std::fs::read_to_string(comparison.path().join(metadata))
                    .unwrap()
                    .trim(),
                comparison.path().canonicalize().unwrap().to_str().unwrap()
            );
            assert_eq!(
                std::fs::read_to_string(candidate.path().join(metadata)).unwrap(),
                "candidate metadata"
            );
        });
    }

    /// A fresh workspace with an already-installed lockfile restores the saved
    /// outputs instead of reinstalling; a different lockfile installs again.
    #[test]
    fn fresh_workspace_with_installed_lockfile_restores_outputs_without_reinstalling() {
        let timing_dir = tempfile::tempdir().unwrap();
        let timing_store = crate::observation::ObservationStore::open_initialized_at(
            timing_dir.path().join("timing.db"),
        )
        .unwrap();
        let timing_run = timing_store
            .start_run(crate::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing = crate::observation::phase_context::for_run(&timing_store, &timing_run.id);
        // Waiting on the shared lockfile cache and installing are separate
        // phases, so a slow hydration names which one it spent its time in.
        let phase_count = |id: &str| {
            timing_store
                .phase_spans(&timing_run.id)
                .unwrap()
                .spans
                .iter()
                .filter(|span| span.id == id)
                .count()
        };
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            let bin = tempfile::tempdir().expect("bin dir");
            let installs = bin.path().join("installs");
            homeboy_test_support::write_executable(
                bin.path().join("npm"),
                &format!(
                    "#!/bin/sh\nif test \"$1\" = --version; then echo 10.0.0; exit 0; fi\nif test \"$1\" = run; then echo \"$2\" >> {}.scripts; exit 0; fi\nmkdir -p node_modules/.bin && echo dep > node_modules/dep && ln -s ../dep node_modules/.bin/dep && echo install >> {}\nif test -d packages/a; then mkdir -p packages/a/node_modules && echo member > packages/a/node_modules/dep; fi\n",
                    installs.display(),
                    installs.display()
                ),
                0o755,
            )
            .expect("fake npm");
            let mut policy = hydration_policy(
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(Vec::new())),
            );
            policy.environment.set.insert(
                "PATH".to_string(),
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let hydrate_with = |lockfile: &str, package: &str| {
                let workspace = tempfile::tempdir().expect("workspace");
                std::fs::write(workspace.path().join("package.json"), package).unwrap();
                if package.contains("workspaces") {
                    std::fs::create_dir_all(workspace.path().join("packages/a")).unwrap();
                    std::fs::write(
                        workspace.path().join("packages/a/package.json"),
                        r#"{"name":"a"}"#,
                    )
                    .unwrap();
                }
                std::fs::write(workspace.path().join("package-lock.json"), lockfile).unwrap();
                let outcome =
                    hydrate_declared_dependencies(workspace.path(), "fixture", ".", &policy)
                        .expect("hydration")
                        .remove(0);
                let link = std::fs::read_link(workspace.path().join("node_modules/.bin/dep"));
                (outcome.status, outcome.reason, link.ok(), workspace)
            };
            let hydrate = |lockfile: &str| {
                hydrate_with(
                    lockfile,
                    r#"{"name":"fixture","dependencies":{"dep":"1.0.0"}}"#,
                )
            };
            let install_count = || std::fs::read_to_string(&installs).unwrap().lines().count();

            let (status, ..) = hydrate("lock-v1");
            assert_eq!(status, DependencyHydrationStatus::Succeeded);
            let (status, reason, link, _workspace) = hydrate("lock-v1");
            assert_eq!(status, DependencyHydrationStatus::Reused);
            assert_eq!(reason, "lockfile_output_cache_hit");
            assert_eq!(
                (
                    phase_count(HYDRATION_CACHE_WAIT_PHASE),
                    phase_count(HYDRATION_INSTALL_PHASE),
                    phase_count(HYDRATION_CACHE_PUBLISH_PHASE),
                    phase_count(HYDRATION_CACHE_RESTORE_PHASE)
                ),
                (2, 1, 1, 1),
                "both waited on the cache; the first installed and published, the second restored"
            );
            assert_eq!(
                link,
                Some(PathBuf::from("../dep")),
                "symlinks survive restore"
            );
            assert_eq!(install_count(), 1);
            let (status, ..) = hydrate("lock-v2");
            assert_eq!(status, DependencyHydrationStatus::Succeeded);
            assert_eq!(install_count(), 2);
            // An npm workspace restores its members' unhoisted node_modules
            // too, then reruns the root postinstall that the restore skipped.
            let package = r#"{"name":"fixture","workspaces":["packages/*"],"scripts":{"postinstall":"true"},"dependencies":{"dep":"1.0.0"}}"#;
            hydrate_with("lock-v3", package);
            let (status, reason, _, workspace) = hydrate_with("lock-v3", package);
            assert_eq!(status, DependencyHydrationStatus::Reused, "{reason}");
            assert_eq!(install_count(), 3);
            assert_eq!(
                std::fs::read_to_string(workspace.path().join("packages/a/node_modules/dep"))
                    .unwrap(),
                "member\n"
            );
            assert_eq!(
                std::fs::read_to_string(format!("{}.scripts", installs.display())).unwrap(),
                "postinstall\n"
            );
        });
    }

    fn pnpm_workspace_fixture(root: &Path) {
        use std::fs;
        let adapter: serde_json::Value = serde_json::from_str(include_str!(
            "../../../extensions/nodejs/dependency-adapters/examples/nodejs.json"
        ))
        .unwrap();
        fs::write(
            root.join("homeboy.json"),
            serde_json::json!({"id":"fixture", "deps":adapter}).to_string(),
        )
        .unwrap();
        for (name, contents) in [
            ("package.json", r#"{"name":"fixture","scripts":{"postinstall":"generate-client","prepare":"build"},"dependencies":{"dep":"1.0.0"},"pnpm":{"patchedDependencies":{"legacy":"patches/legacy.patch"}}}"#),
            ("pnpm-workspace.yaml", "packages: ['!packages/excluded', './packages/*', 'nested/**/leaf']\npatchedDependencies:\n  dep@1.0.0: patches/dep.patch\n"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\npatchedDependencies:\n  dep@1.0.0: {hash: test, path: patches/dep.patch}\n"),
            (".npmrc", "virtual-store-dir=node_modules/.pnpm\n"),
            (".pnpmfile.cjs", "module.exports = {}\n"),
            ("packages/a/package.json", r#"{"name":"a"}"#),
            ("packages/excluded/package.json", r#"{"name":"excluded"}"#),
            ("nested/deep/leaf/package.json", r#"{"name":"leaf"}"#),
            ("patches/dep.patch", "dep patch"),
            ("patches/legacy.patch", "legacy patch"),
        ] {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
    }

    #[test]
    fn a_pnpm_workspace_declares_member_inputs_and_outputs() {
        crate::test_support::with_isolated_home(|_| {
            let project = tempfile::tempdir().unwrap();
            pnpm_workspace_fixture(project.path());
            let plan = dependency_install_plan(project.path()).unwrap();
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].provider_id, "pnpm");
            let inputs = plan[0]
                .cache_key_files
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            assert_eq!(
                inputs,
                [
                    "package.json",
                    "pnpm-lock.yaml",
                    "pnpm-workspace.yaml",
                    ".npmrc",
                    ".pnpmfile.cjs",
                    "nested/deep/leaf/package.json",
                    "packages/a/package.json",
                    "patches/dep.patch",
                    "patches/legacy.patch",
                ]
                .map(PathBuf::from)
                .into_iter()
                .collect()
            );
            assert_eq!(
                plan[0]
                    .outputs
                    .iter()
                    .map(|output| (output.path.as_str(), output.kind))
                    .collect::<Vec<_>>(),
                [
                    ("node_modules", DependencyInstallOutputKind::Directory),
                    (
                        "nested/deep/leaf/node_modules",
                        DependencyInstallOutputKind::OptionalDirectory
                    ),
                    (
                        "packages/a/node_modules",
                        DependencyInstallOutputKind::OptionalDirectory
                    ),
                ]
            );
        });
    }

    #[test]
    fn an_unresolvable_pnpm_workspace_is_not_cached() {
        crate::test_support::with_isolated_home(|_| {
            use std::fs;
            for (file, contents) in [
                ("pnpm-workspace.yaml", "packages: ["),
                ("pnpm-workspace.yaml", "packages: ['packages/{a,b}']"),
                ("pnpm-workspace.yaml", "packages: ['packages/missing']"),
                ("pnpm-workspace.yaml", "packages: ['../outside']"),
                (
                    "pnpm-workspace.yaml",
                    "packages: [packages/a]\nvirtualStoreDir: ../outside",
                ),
                (
                    "pnpm-workspace.yaml",
                    "packages: [packages/a]\nenableGlobalVirtualStore: true",
                ),
                (
                    "pnpm-workspace.yaml",
                    "packages: [packages/a]\npatchedDependencies: {dep: patches/missing.patch}",
                ),
                ("packages/a/package.json", "not json"),
                (".npmrc", "virtual-store-dir=/outside"),
                (".npmrc", "virtual-store-dir=${VIRTUAL_STORE}"),
                (".npmrc", "recursive-install=false"),
                (".npmrc", "filter=fixture"),
            ] {
                let project = tempfile::tempdir().unwrap();
                pnpm_workspace_fixture(project.path());
                fs::write(project.path().join(file), contents).unwrap();
                let plan = dependency_install_plan(project.path()).unwrap();
                assert_eq!(plan.len(), 1, "{file}: {contents}");
                assert!(plan[0].cache_key_files.is_empty(), "{file}: {contents}");
            }
        });
    }

    #[test]
    fn a_restored_pnpm_install_runs_the_root_install_scripts() {
        crate::test_support::with_isolated_home(|_| {
            use std::fs;
            let bin = tempfile::tempdir().unwrap();
            for (name, script) in [
                ("node", "#!/bin/sh\necho v24.0.0\n"),
                (
                    "pnpm",
                    r#"#!/bin/sh
set -eu
case "$*" in
    --version) echo 10.0.0 ;;
    'install --frozen-lockfile')
        mkdir -p node_modules packages/a/node_modules generated
        echo dep > node_modules/dep
        ln -s ../../../node_modules/dep packages/a/node_modules/dep
        echo install > generated/scripts
        ;;
    'run postinstall'|'run prepare')
        test -f packages/a/node_modules/dep
        mkdir -p generated
        echo "$2" >> generated/scripts
        ;;
    *) exit 64 ;;
esac
"#,
                ),
            ] {
                homeboy_test_support::write_executable(bin.path().join(name), script, 0o755)
                    .unwrap();
            }
            let mut policy = DependencyHydrationPolicy::default();
            policy.environment.set.insert(
                "PATH".into(),
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let hydrate = |change: Option<(&str, &str)>| {
                let project = tempfile::tempdir().unwrap();
                pnpm_workspace_fixture(project.path());
                if let Some((file, contents)) = change {
                    fs::write(project.path().join(file), contents).unwrap();
                }
                let outcome =
                    hydrate_declared_dependencies(project.path(), "fixture", ".", &policy)
                        .unwrap()
                        .remove(0);
                (project, outcome)
            };
            let (_, first) = hydrate(None);
            assert_eq!(
                first.status,
                DependencyHydrationStatus::Succeeded,
                "{first:?}"
            );
            let (restored, second) = hydrate(None);
            assert_eq!(
                second.status,
                DependencyHydrationStatus::Reused,
                "{second:?}"
            );
            assert_eq!(second.reason, "lockfile_output_cache_hit");
            assert_eq!(
                fs::read_to_string(restored.path().join("generated/scripts")).unwrap(),
                "postinstall\nprepare\n"
            );
            assert_eq!(
                fs::read_to_string(restored.path().join("packages/a/node_modules/dep")).unwrap(),
                "dep\n"
            );
            assert!(!restored
                .path()
                .join("nested/deep/leaf/node_modules")
                .exists());
            for change in [
                (
                    "packages/a/package.json",
                    r#"{"name":"a","version":"2.0.0"}"#,
                ),
                ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n# changed"),
                ("patches/dep.patch", "updated patch"),
            ] {
                let (_, outcome) = hydrate(Some(change));
                assert_eq!(
                    outcome.status,
                    DependencyHydrationStatus::Succeeded,
                    "{change:?}: {outcome:?}"
                );
            }
        });
    }

    #[test]
    fn a_restored_pnpm_install_runs_the_member_install_scripts() {
        crate::test_support::with_isolated_home(|_| {
            use std::fs;
            let bin = tempfile::tempdir().unwrap();
            for (name, script) in [
                ("node", "#!/bin/sh\necho v24.0.0\n"),
                (
                    "pnpm",
                    r#"#!/bin/sh
set -eu
case "$*" in
    --version) echo 10.0.0 ;;
    'install --frozen-lockfile')
        mkdir -p node_modules packages/a/node_modules
        touch node_modules/dep packages/a/node_modules/dep
        ;;
    '--recursive --include-workspace-root --sort --no-reverse --bail --workspace-concurrency=1 exec -- sh -c '*)
        shift 8
        # Simulate pnpm visiting the full graph with a dependency before its consumer.
        for dir in nested/deep/leaf packages/a .; do
            (cd "$dir" && "$@") || exit $?
        done
        ;;
    '--dir ./nested/deep/leaf run preinstall') touch nested/deep/leaf/ready ;;
    '--dir ./nested/deep/leaf run postinstall')
        test -f nested/deep/leaf/ready
        touch nested/deep/leaf/generated
        ;;
    '--dir ./packages/a run postinstall')
        test -f packages/a/node_modules/dep
        test -f nested/deep/leaf/generated
        test "${FAIL_MEMBER:-0}" = 0 || exit 23
        touch packages/a/generated
        ;;
    'run postinstall') test -f packages/a/generated; touch root-generated ;;
    'run prepare') test -f root-generated ;;
    *) exit 64 ;;
esac
"#,
                ),
            ] {
                homeboy_test_support::write_executable(bin.path().join(name), script, 0o755)
                    .unwrap();
            }
            let mut policy = DependencyHydrationPolicy::default();
            policy.environment.set.insert(
                "PATH".into(),
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
            let hydrate = |policy: &DependencyHydrationPolicy| {
                let project = tempfile::tempdir().unwrap();
                pnpm_workspace_fixture(project.path());
                for (path, manifest) in [
                    (
                        "packages/a",
                        r#"{"name":"a","dependencies":{"leaf":"workspace:*"},"scripts":{"postinstall":"generate"}}"#,
                    ),
                    (
                        "nested/deep/leaf",
                        r#"{"name":"leaf","scripts":{"postinstall":"generate","preinstall":"prepare-inputs"}}"#,
                    ),
                ] {
                    fs::write(project.path().join(path).join("package.json"), manifest).unwrap();
                }
                let outcome = hydrate_declared_dependencies(project.path(), "fixture", ".", policy)
                    .unwrap()
                    .remove(0);
                (project, outcome)
            };
            let (_, installed) = hydrate(&policy);
            assert_eq!(
                installed.status,
                DependencyHydrationStatus::Succeeded,
                "{installed:?}"
            );
            let (restored, reused) = hydrate(&policy);
            assert_eq!(
                reused.status,
                DependencyHydrationStatus::Reused,
                "{reused:?}"
            );
            assert_eq!(reused.reason, "lockfile_output_cache_hit");
            assert!(restored.path().join("packages/a/generated").is_file());
            assert!(restored.path().join("root-generated").is_file());

            policy
                .environment
                .set
                .insert("FAIL_MEMBER".into(), "1".into());
            let (restored, failed) = hydrate(&policy);
            assert_eq!(
                failed.status,
                DependencyHydrationStatus::Failed,
                "{failed:?}"
            );
            assert_eq!(failed.exit_code, Some(23));
            assert!(!restored.path().join("root-generated").exists());
        });
    }

    #[test]
    fn detected_builtin_adapters_declare_deterministic_outputs() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());

            for (manager, lockfile) in [
                ("pnpm", "pnpm-lock.yaml"),
                ("yarn", "yarn.lock"),
                ("npm", "package-lock.json"),
            ] {
                let project = tempfile::tempdir().expect("node project");
                std::fs::write(
                    project.path().join("package.json"),
                    r#"{"name":"fixture","dependencies":{"fixture-dependency":"1.0.0"}}"#,
                )
                .expect("package");
                std::fs::write(project.path().join(lockfile), "").expect("lockfile");

                let plan = dependency_install_plan(project.path()).expect("detected node plan");

                assert_eq!(plan.len(), 1);
                assert_eq!(plan[0].provider_id, manager);
                assert_eq!(
                    plan[0].outputs,
                    vec![DependencyInstallOutput {
                        path: "node_modules".to_string(),
                        kind: DependencyInstallOutputKind::Directory,
                    }]
                );
            }

            let project = tempfile::tempdir().expect("composer project");
            std::fs::write(project.path().join("composer.json"), "{}").expect("manifest");
            let plan = dependency_install_plan(project.path()).expect("detected composer plan");
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].provider_id, "composer");
            assert_eq!(
                plan[0].outputs,
                vec![
                    DependencyInstallOutput {
                        path: "vendor".to_string(),
                        kind: DependencyInstallOutputKind::Directory,
                    },
                    DependencyInstallOutput {
                        path: "vendor/autoload.php".to_string(),
                        kind: DependencyInstallOutputKind::File,
                    },
                ]
            );
        });
    }

    /// Components without an applicable extension deps runner use installed
    /// adapters, including in CI. An adapter that declares its lockfile reports
    /// without installing anything; one that does not, reports none.
    #[test]
    fn adapter_status_reports_locked_versions_from_its_declared_lockfile() {
        crate::test_support::with_isolated_home(|home| {
            let root = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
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
                        "package_identity":{
                            "manifest":"composer.json",
                            "name":"name",
                            "dependencies":["require","require-dev"],
                            "lockfile":{
                                "path":"composer.lock",
                                "packages":["packages","packages-dev"],
                                "reference":["source.reference","dist.reference"]
                            }
                        },
                        "outputs":[{"path":"vendor","kind":"directory"}]
                    }]
                }"#,
            )
            .expect("composer adapter");

            let project = tempfile::tempdir().expect("project");
            std::fs::write(
                project.path().join("composer.json"),
                r#"{
                    "name":"acme/app",
                    "require":{"php":">=8.2","acme/registry":"0.18.0","acme/archive":"0.3.0"},
                    "require-dev":{"acme/dev-tool":"^1.0"}
                }"#,
            )
            .expect("composer.json");
            std::fs::write(
                project.path().join("composer.lock"),
                r#"{
                    "packages":[
                        {"name":"acme/registry","version":"v0.18.0","source":{"reference":"0fb5ab77"}},
                        {"name":"acme/archive","version":"0.3.0","dist":{"reference":"42849ace"}}
                    ],
                    "packages-dev":[
                        {"name":"acme/dev-tool","version":"1.4.2","source":{"reference":"153d0531"}}
                    ]
                }"#,
            )
            .expect("composer.lock");

            let path = project.path().display().to_string();
            let locked = status(None, Some(&path), None).expect("adapter status");
            assert_eq!(locked.package_manager, "composer");
            let by_name = |name: &str| {
                locked
                    .packages
                    .iter()
                    .find(|package| package.name == name)
                    .unwrap_or_else(|| panic!("missing {name}"))
                    .clone()
            };

            let registry = by_name("acme/registry");
            assert_eq!(registry.locked_version.as_deref(), Some("v0.18.0"));
            assert_eq!(registry.locked_reference.as_deref(), Some("0fb5ab77"));
            let archive = by_name("acme/archive");
            assert_eq!(archive.locked_version.as_deref(), Some("0.3.0"));
            assert_eq!(
                archive.locked_reference.as_deref(),
                Some("42849ace"),
                "dist reference is the fallback when there is no source"
            );
            assert_eq!(
                by_name("acme/dev-tool").locked_version.as_deref(),
                Some("1.4.2")
            );
            assert_eq!(
                by_name("php").locked_version,
                None,
                "a platform requirement is never locked"
            );

            std::fs::remove_file(project.path().join("composer.lock")).expect("drop lock");
            let unlocked = status(None, Some(&path), None).expect("status without a lock");
            assert!(
                unlocked
                    .packages
                    .iter()
                    .all(|package| package.locked_version.is_none()),
                "no lockfile means nothing is reported as locked"
            );
        });
    }

    #[test]
    fn adapter_hydration_skips_explicitly_dependency_free_project() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            let project = tempfile::tempdir().expect("node project");
            std::fs::write(
                project.path().join("package.json"),
                r#"{"name":"dependency-free-fixture","private":true}"#,
            )
            .expect("package");

            let outcomes = hydrate_declared_dependencies(
                project.path(),
                "destination_gate_workspace",
                "",
                &DependencyHydrationPolicy::default(),
            )
            .expect("dependency-free package needs no hydration");

            assert!(outcomes.is_empty());
            assert!(!project.path().join("node_modules").exists());
        });
    }

    /// A package manager's `status` command is a readiness probe. For pnpm and
    /// yarn it is `install --frozen-lockfile --offline`, which fails on any
    /// checkout whose store is empty — every fresh CI runner. Installing must
    /// not depend on that probe succeeding, because populating the store is
    /// exactly what the install is for.
    #[test]
    fn install_runs_even_when_the_readiness_probe_fails_on_a_fresh_checkout() {
        crate::test_support::with_isolated_home(|home| {
            let root = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
            std::fs::create_dir_all(root.join("examples")).expect("adapter directory");
            std::fs::write(
                root.join("index.json"),
                r#"{
                    "schema":"homeboy-extension/dependency-adapter-index/v1",
                    "manifests":[{"id":"offline-probe","ecosystem":"nodejs","path":"examples/offline-probe.json"}]
                }"#,
            )
            .expect("adapter index");
            std::fs::write(
                root.join("examples/offline-probe.json"),
                r#"{
                    "schema":"homeboy-extension/dependency-adapter-manifest/v1",
                    "id":"offline-probe",
                    "version":1,
                    "ecosystem":"nodejs",
                    "project_signals":{"root_files":["package.json"]},
                    "package_managers":[{
                        "id":"offline-probe-pm",
                        "selection":{"priority":1,"default":true,"files":["offline-probe.lock"]},
                        "commands":{
                            "status":{"command":"echo 'missing from the store, cannot download offline' >&2; exit 1","success_exit_codes":[0]},
                            "install":{"command":"touch installed.marker","success_exit_codes":[0]}
                        },
                        "outputs":[{"path":"installed.marker","kind":"file"}]
                    }]
                }"#,
            )
            .expect("adapter manifest");

            let project = tempfile::tempdir().expect("project");
            std::fs::write(
                project.path().join("package.json"),
                r#"{"name":"fresh-checkout","private":true}"#,
            )
            .expect("package.json");
            std::fs::write(project.path().join("offline-probe.lock"), "").expect("lockfile");
            let component = Component {
                id: "fresh-checkout".to_string(),
                local_path: project.path().display().to_string(),
                ..Default::default()
            };

            let result = install_for_resolved(&component, project.path())
                .expect("a failing readiness probe must not block the install")
                .expect("the project exposes a dependency provider");

            assert_eq!(result.package_manager, "offline-probe-pm");
            assert_eq!(result.installs.len(), 1);
            assert_eq!(result.installs[0].status, Some(0));
            assert!(project.path().join("installed.marker").is_file());
        });
    }

    /// #15039: Lab staging of a shared-repository worktree that also registers
    /// a nested component uses the identity recorded at admission (`--repo`).
    #[test]
    fn dependency_install_plan_uses_admitted_component_for_nested_worktree() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            let root = tempfile::tempdir().expect("repository root");
            let primary = root.path().join("blocks-engine");
            let nested = primary.join("php-transformer");
            let worktree = root
                .path()
                .join("blocks-engine@fix-issue-2194-blocks-engine");
            std::fs::create_dir_all(&nested).expect("nested component");
            crate::test_support::run_git_fixture_command(&primary, &["init", "-q"]);
            crate::test_support::run_git_fixture_command(
                &primary,
                &["config", "user.email", "test@example.com"],
            );
            crate::test_support::run_git_fixture_command(
                &primary,
                &["config", "user.name", "Test"],
            );
            crate::test_support::run_git_fixture_command(
                &primary,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://example.test/org/blocks-engine.git",
                ],
            );
            std::fs::write(primary.join("README.md"), "root\n").expect("readme");
            std::fs::write(nested.join("composer.json"), "{}").expect("composer manifest");
            crate::test_support::run_git_fixture_command(&primary, &["add", "."]);
            crate::test_support::run_git_fixture_command(&primary, &["commit", "-qm", "base"]);
            crate::test_support::run_git_fixture_command(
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

            dependency_install_plan_for_component(&worktree, Some("blocks-engine"))
                .expect("admitted --repo identity stages the shared-repository worktree");
        });
    }

    #[test]
    fn dependency_install_plan_records_the_component_root_within_its_repository() {
        crate::test_support::with_isolated_home(|home| {
            write_builtin_dependency_adapters(home.path());
            for (relative, expected) in [("php-transformer", "php-transformer"), ("", "")] {
                let repository = tempfile::tempdir().expect("repository");
                crate::test_support::run_git_fixture_command(repository.path(), &["init", "-q"]);
                let component = repository.path().join(relative);
                std::fs::create_dir_all(&component).expect("component dir");
                std::fs::write(component.join("composer.json"), "{}").expect("composer manifest");

                let plan = dependency_install_plan(&component).expect("composer plan");

                assert_eq!(plan.len(), 1);
                assert_eq!(plan[0].provider_id, "composer");
                assert_eq!(plan[0].workspace_relative_root, expected);
            }
        });
    }

    #[test]
    fn dependency_install_plan_rejects_traversal_roots_and_outputs() {
        let workspace = tempfile::tempdir().expect("workspace");
        let step = |root: &str| DependencyInstallPlanStep {
            adapter_id: None,
            provider_id: "fixture".to_string(),
            invocation: DependencyInstallInvocation::Argv { argv: Vec::new() },
            workspace_relative_root: root.to_string(),
            outputs: Vec::new(),
            cache_key_files: Vec::new(),
            download_cache_env: None,
            after_restore: None,
        };
        let output = DependencyInstallOutput {
            path: "../outside".to_string(),
            kind: DependencyInstallOutputKind::Directory,
        };

        assert!(
            dependency_install_step_workspace_root(workspace.path(), &step("../outside")).is_err()
        );
        assert!(dependency_install_step_output_path(workspace.path(), &step(""), &output).is_err());
    }

    fn hydration_policy(
        cancelled: Arc<AtomicBool>,
        progress: Arc<Mutex<Vec<String>>>,
    ) -> DependencyHydrationPolicy {
        // Fixtures exec freshly written scripts, whose first launch on macOS
        // waits on a code-signing scan that can exceed a sub-second window
        // under load. Only the stall test opts into a short no-progress bound.
        DependencyHydrationPolicy {
            timeout: Duration::from_secs(3),
            no_progress_timeout: Duration::from_secs(3),
            heartbeat_interval: Duration::from_millis(10),
            is_cancelled: Arc::new(move || cancelled.load(Ordering::SeqCst)),
            on_progress: Arc::new(move |event| {
                progress.lock().unwrap().push(event.phase.clone());
            }),
            ..Default::default()
        }
    }

    #[test]
    fn hydration_heartbeat_preserves_generic_child_phase_and_current() {
        let heartbeat = homeboy_engine_primitives::command::SupervisedCommandHeartbeat {
            elapsed: Duration::from_millis(4_200),
            last_progress_elapsed: Some(Duration::from_millis(175)),
            progress: Some(homeboy_engine_primitives::command::CommandProgress {
                phase: "building".to_string(),
                current: Some("shared-component".to_string()),
                ..Default::default()
            }),
            output_tail: String::new(),
        };

        let progress = hydration_progress("fixture-provider", "installing", &heartbeat);

        assert_eq!(progress.provider_id, "fixture-provider");
        assert_eq!(progress.phase, "building");
        assert_eq!(progress.current.as_deref(), Some("shared-component"));
        assert_eq!(progress.last_progress_ms_ago, Some(175));
    }

    #[test]
    fn nodejs_deps_reuses_current_install_and_refreshes_changed_lockfile() {
        crate::extension::component_script::register_component_script_runner();
        crate::test_support::with_isolated_home(|home| {
            let extension = home.path().join(".config/homeboy/extensions/nodejs");
            std::fs::create_dir_all(&extension).unwrap();
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions/nodejs");
            assert!(std::process::Command::new("cp")
                .args([
                    "-R",
                    source.join("scripts").to_str().unwrap(),
                    extension.to_str().unwrap()
                ])
                .status()
                .unwrap()
                .success());
            assert!(std::process::Command::new("cp")
                .args([
                    "-R",
                    source.join("../scripts").to_str().unwrap(),
                    extension.parent().unwrap().to_str().unwrap()
                ])
                .status()
                .unwrap()
                .success());
            assert!(std::process::Command::new("cp")
                .args([
                    "-R",
                    source.join("dependency-adapters").to_str().unwrap(),
                    extension.to_str().unwrap()
                ])
                .status()
                .unwrap()
                .success());
            std::fs::write(
                extension.join("nodejs.json"),
                r#"{
                "name":"Node.js", "version":"1.0.0",
                "deps":{"extension_script":"scripts/deps/deps-runner.sh"},
                "provides":{"discovery_markers":[{"all":["package.json"]}]}
            }"#,
            )
            .unwrap();
            let root = tempfile::tempdir().unwrap();
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture","extensions":{"nodejs":{}}}"#,
            )
            .unwrap();
            std::fs::write(
                root.path().join("package.json"),
                r#"{"name":"fixture","version":"1.0.0"}"#,
            )
            .unwrap();
            let lock = r#"{"name":"fixture","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fixture","version":"1.0.0"}}}"#;
            std::fs::write(root.path().join("package-lock.json"), lock).unwrap();
            let modules = root.path().join("node_modules");
            std::fs::create_dir(&modules).unwrap();
            std::fs::write(modules.join("sentinel"), "keep").unwrap();
            std::fs::write(modules.join(".package-lock.json"), lock).unwrap();
            let hydrate = || {
                hydrate_declared_dependencies(
                    root.path(),
                    "fixture",
                    ".",
                    &DependencyHydrationPolicy::default(),
                )
                .unwrap()
            };
            let outcomes = hydrate();
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Reused);
            assert!(modules.join("sentinel").exists());
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(root.path().join("package-lock.json"), format!("{lock}\n")).unwrap();
            let outcomes = hydrate();
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Succeeded);
            assert!(!modules.join("sentinel").exists());
        });
    }

    #[test]
    fn provider_declared_reusable_state_skips_install() {
        let timing_dir = tempfile::tempdir().unwrap();
        let timing_store = crate::observation::ObservationStore::open_initialized_at(
            timing_dir.path().join("timing.db"),
        )
        .unwrap();
        let timing_run = timing_store
            .start_run(crate::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let _timing = crate::observation::phase_context::for_run(&timing_store, &timing_run.id);

        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{
                    "provider":"fixture-provider",
                    "commands":{
                        "reusable":{
                            "argv":["sh","-c","exit 0"],
                            "reusable_reason":"fixture_state_matches",
                            "stale_reason":"fixture_state_differs"
                        },
                        "install":{"argv":["sh","-c","printf installed > install-ran"]}
                    }
                }}"#,
            )
            .expect("provider manifest");
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &hydration_policy(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(Mutex::new(Vec::new())),
                ),
            )
            .expect("reusable state assessment");

            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Reused);
            assert_eq!(outcomes[0].reason, "fixture_state_matches");
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::NotStarted
            );
            assert!(!root.path().join("install-ran").exists());
            let spans = timing_store.phase_spans(&timing_run.id).unwrap().spans;
            let span = spans
                .iter()
                .find(|span| span.id == "stage.dependency_hydration")
                .expect("persisted phase");
            assert_eq!(
                span.status,
                homeboy_engine_primitives::phase_timing::PhaseStatus::Ok
            );
            assert!(span.duration_ms.is_some());
        });
    }

    #[cfg(unix)]
    #[test]
    fn prepared_dependency_roots_are_not_installed_again() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().unwrap();
            let prepared = root.path().join("prepared");
            let other = root.path().join("other");
            let write_manifest = |cwd: &Path, provider: &str| {
                std::fs::create_dir_all(cwd).unwrap();
                std::fs::write(
                    cwd.join("homeboy.json"),
                    serde_json::json!({"id":"fixture-deps","deps":{
                        "provider":provider,"commands":{
                            "install":{"argv":["sh","-c","printf installed > install-ran"]}
                        }
                    }})
                    .to_string(),
                )
                .unwrap();
            };
            write_manifest(&prepared, "fixture");
            write_manifest(&other, "fixture");
            let roots: DependencyHydrationRoots =
                [(prepared.canonicalize().unwrap(), "fixture".to_string())]
                    .into_iter()
                    .collect();
            let _roots = crate::test_support::EnvVarGuard::set(
                PREPARED_DEPENDENCY_ROOTS_ENV,
                serde_json::to_string(&roots).unwrap(),
            );
            let hydrate = |cwd: &Path| {
                hydrate_declared_dependencies(
                    cwd,
                    "fixture",
                    ".",
                    &DependencyHydrationPolicy::default(),
                )
            };
            let reused = hydrate(&prepared);
            let prepared_installed = prepared.join("install-ran").exists();
            let unprepared_root = hydrate(&other);
            write_manifest(&prepared, "other-provider");
            let unprepared_provider = hydrate(&prepared);
            let reused = reused.unwrap();
            assert_eq!(reused.len(), 1);
            assert_eq!(reused[0].status, DependencyHydrationStatus::Reused);
            assert_eq!(reused[0].reason, "prepared_by_gate_setup");
            assert!(!prepared_installed);
            for (outcomes, cwd) in [(unprepared_root, other), (unprepared_provider, prepared)] {
                let outcomes = outcomes.unwrap();
                assert_eq!(outcomes.len(), 1);
                assert_eq!(outcomes[0].status, DependencyHydrationStatus::Succeeded);
                assert!(cwd.join("install-ran").is_file());
            }
            let _malformed =
                crate::test_support::EnvVarGuard::set(PREPARED_DEPENDENCY_ROOTS_ENV, "[");
            // The declared pair would have matched if the declaration had parsed.
            write_manifest(&root.path().join("prepared"), "fixture");
            assert_eq!(
                hydrate(&root.path().join("prepared")).unwrap()[0].status,
                DependencyHydrationStatus::Succeeded
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn stale_state_runs_exact_declared_command_and_reports_progress() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            homeboy_test_support::write_executable(root.path().join("install-fixture"), "#!/bin/sh\nprintf '%s' \"$*\" > invoked-argv\nprintf '%s|%s' \"$CI\" \"$PWD\" > execution-context\nprintf ready > prepared.state\n", 0o755)
            .expect("fixture installer");

            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{
                    "provider":"fixture-provider",
                    "commands":{
                        "reusable":{
                            "argv":["sh","-c","exit 1"],
                            "reusable_reason":"fixture_state_matches",
                            "stale_reason":"fixture_state_differs"
                        },
                        "install":{"argv":["./install-fixture","--mode","declared"]}
                    },
                    "outputs":[{"path":"prepared.state","kind":"file"}]
                }}"#,
            )
            .expect("provider manifest");
            let progress = Arc::new(Mutex::new(Vec::new()));
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &hydration_policy(Arc::new(AtomicBool::new(false)), Arc::clone(&progress)),
            )
            .expect("stale state hydration");

            assert_eq!(
                std::fs::read_to_string(root.path().join("invoked-argv")).unwrap_or_else(
                    |error| panic!(
                        "declared command was not invoked: {error}; outcomes: {outcomes:#?}"
                    )
                ),
                "--mode declared"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("execution-context")).unwrap(),
                format!("true|{}", root.path().display())
            );
            assert_eq!(
                outcomes[0].status,
                DependencyHydrationStatus::Succeeded,
                "declared command outcome: {outcomes:#?}"
            );
            assert_eq!(outcomes[0].reason, "fixture_state_differs");
            assert_eq!(
                outcomes[0].command,
                vec!["./install-fixture", "--mode", "declared"]
            );
            let progress = progress.lock().unwrap();
            assert!(progress
                .iter()
                .any(|phase| phase == "assessing_reusable_state"));
            assert!(progress.iter().any(|phase| phase == "installing"));
        });
    }

    #[test]
    fn stalled_declared_install_retries_and_succeeds() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture-provider","commands":{"install":{"argv":["sh","-c","if [ ! -f attempted ]; then touch attempted; sleep 5; fi; touch prepared.state"]}},"outputs":[{"path":"prepared.state","kind":"file"}]}}"#,
            )
            .expect("provider manifest");
            use homeboy_engine_primitives::phase_timing::{capture_spans, PhaseStatus};
            let (outcomes, timing) = capture_spans(|| {
                hydrate_declared_dependencies(
                    root.path(),
                    "fixture",
                    ".",
                    &DependencyHydrationPolicy {
                        no_progress_timeout: Duration::from_millis(150),
                        ..hydration_policy(
                            Arc::new(AtomicBool::new(false)),
                            Arc::new(Mutex::new(Vec::new())),
                        )
                    },
                )
                .expect("retried hydration outcome")
            });
            let installs = timing
                .spans
                .iter()
                .filter(|span| span.id == HYDRATION_INSTALL_PHASE)
                .map(|span| (span.status, span.duration_ms.is_some()))
                .collect::<Vec<_>>();
            assert_eq!(
                installs,
                [(PhaseStatus::Failed, true), (PhaseStatus::Ok, true)]
            );

            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Succeeded);
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::Completed
            );
            assert_eq!(outcomes[0].install_attempts, 2);
            assert!(root.path().join("prepared.state").is_file());
        });
    }

    #[test]
    fn stalled_declared_install_is_bounded_by_no_progress() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture-provider","commands":{"install":{"argv":["sh","-c","sleep 5"]}}}}"#,
            )
            .expect("provider manifest");
            let started = Instant::now();
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &DependencyHydrationPolicy {
                    timeout: Duration::from_secs(8),
                    no_progress_timeout: Duration::from_millis(150),
                    ..hydration_policy(
                        Arc::new(AtomicBool::new(false)),
                        Arc::new(Mutex::new(Vec::new())),
                    )
                },
            )
            .expect("bounded hydration outcome");

            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Failed);
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::NoProgress
            );
            assert_eq!(outcomes[0].install_attempts, 3);
            // NoProgress (asserted above) proves which bound fired; the elapsed
            // check leaves room for three process-group teardowns under load,
            // while proving the retries share a bounded total budget.
            assert!(started.elapsed() < Duration::from_secs(8));
        });
    }

    #[test]
    fn upward_selection_hydrates_the_matched_root_without_losing_package_identity() {
        crate::test_support::with_isolated_home(|home| {
            let root = tempfile::tempdir().expect("workspace");
            let child = root.path().join("child");
            std::fs::create_dir_all(child.join("deps")).unwrap();
            std::fs::create_dir_all(root.path().join("deps")).unwrap();
            assert!(homeboy_test_support::git::GitFixture::new(root.path())
                .try_execute(&["init", "--quiet"])
                .map(|output| output.status)
                .unwrap()
                .success());
            std::fs::write(root.path().join("workspace.lock"), "").unwrap();
            std::fs::write(
                child.join("project.json"),
                r#"{"name":"child","dependencies":{"library":"1"}}"#,
            )
            .unwrap();
            let adapters = home
                .path()
                .join(".config/homeboy/extensions/dependency-adapters");
            std::fs::create_dir_all(&adapters).unwrap();
            std::fs::write(
                adapters.join("index.json"),
                r#"{
                "schema":"homeboy-extension/dependency-adapter-index/v1",
                "manifests":[{"id":"fixture","ecosystem":"fixture","path":"fixture.json"}]
            }"#,
            )
            .unwrap();
            std::fs::write(adapters.join("fixture.json"), r#"{
                "schema":"homeboy-extension/dependency-adapter-manifest/v1",
                "id":"fixture","version":1,"ecosystem":"fixture",
                "project_signals":{"root_files":["project.json"]},
                "package_managers":[{
                    "id":"fixture","selection":{"priority":1,"files":["workspace.lock"],"search":"upward"},
                    "commands":{"install":{"command":"mkdir -p deps && printf installed > deps/installed"}},
                    "package_identity":{"manifest":"project.json","name":"name","dependencies":["dependencies"]},
                    "outputs":[{"path":"deps","kind":"directory"}]
                }]
            }"#).unwrap();

            let plan = dependency_install_plan(&child).expect("portable install plan");
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].workspace_relative_root, "");
            assert_eq!(
                dependency_install_step_output_path(root.path(), &plan[0], &plan[0].outputs[0])
                    .unwrap(),
                root.path().join("deps")
            );
            let identity = status(None, Some(&child.display().to_string()), None).unwrap();
            assert_eq!(identity.packages[0].name, "library");

            let outcomes = hydrate_declared_dependencies(
                &child,
                "fixture",
                "child",
                &hydration_policy(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(Mutex::new(Vec::new())),
                ),
            )
            .unwrap();
            assert_eq!(
                outcomes[0].status,
                DependencyHydrationStatus::Succeeded,
                "{outcomes:?}"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("deps/installed")).unwrap(),
                "installed"
            );
            assert!(!child.join("deps/installed").exists());
        });
    }

    #[test]
    fn hydration_validates_install_cwd_outputs_and_reports_missing_paths() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("workspace");
            std::fs::create_dir_all(root.path().join("stage")).unwrap();
            std::fs::write(root.path().join("ready"), "wrong root").unwrap();
            let manifest = root.path().join("homeboy.json");
            std::fs::write(&manifest, r#"{"id":"fixture-deps","deps":{
                "provider":"fixture",
                "commands":{"install":{"argv":["sh","-c","printf installed > ready"],"cwd":"stage"}},
                "outputs":[{"path":"ready","kind":"file"}]
            }}"#).unwrap();
            let policy = hydration_policy(
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(Vec::new())),
            );
            let outcomes =
                hydrate_declared_dependencies(root.path(), "fixture", ".", &policy).unwrap();
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Succeeded);
            assert_eq!(
                std::fs::read_to_string(root.path().join("stage/ready")).unwrap(),
                "installed"
            );

            std::fs::remove_file(root.path().join("stage/ready")).unwrap();
            std::fs::write(
                &manifest,
                r#"{"id":"fixture-deps","deps":{
                "provider":"fixture",
                "commands":{"install":{"argv":["sh","-c","true"],"cwd":"stage"}},
                "outputs":[{"path":"ready","kind":"file"}]
            }}"#,
            )
            .unwrap();
            let outcomes =
                hydrate_declared_dependencies(root.path(), "fixture", ".", &policy).unwrap();
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Failed);
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::OutputValidationFailed
            );
            assert_eq!(outcomes[0].exit_code, Some(0));
            assert_eq!(
                outcomes[0].missing_outputs,
                vec![root.path().join("stage/ready").display().to_string()]
            );

            std::fs::create_dir(root.path().join("stage/empty")).unwrap();
            std::fs::write(
                &manifest,
                r#"{"id":"fixture-deps","deps":{
                "provider":"fixture",
                "commands":{"reusable":{"argv":["sh","-c","true"]},
                    "install":{"argv":["sh","-c","true"],"cwd":"stage"}},
                "outputs":[{"path":"empty","kind":"directory"}]
            }}"#,
            )
            .unwrap();
            let outcomes =
                hydrate_declared_dependencies(root.path(), "fixture", ".", &policy).unwrap();
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::OutputValidationFailed
            );
            assert_eq!(
                outcomes[0].missing_outputs,
                vec![root.path().join("stage/empty").display().to_string()]
            );
        });
    }

    #[test]
    fn failed_declared_install_retains_bounded_command_evidence() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture-provider","commands":{"install":{"argv":["sh","-c","printf 'install output'; printf 'install failure' >&2; exit 23"]}}}}"#,
            )
            .expect("provider manifest");

            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &hydration_policy(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(Mutex::new(Vec::new())),
                ),
            )
            .expect("failed hydration outcome");

            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Failed);
            assert_eq!(outcomes[0].exit_code, Some(23));
            assert!(outcomes[0].reason.contains("exited with code Some(23)"));
            assert!(outcomes[0].reason.contains("sh -c"));
            assert!(!outcomes[0]
                .reason
                .contains("provider_did_not_declare_reusable_state"));
            assert_eq!(outcomes[0].cwd, root.path().display().to_string());
            assert_eq!(outcomes[0].stdout, "install output");
            assert_eq!(outcomes[0].stderr, "install failure");
        });
    }

    #[test]
    fn cancellation_stops_declared_install() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{"provider":"fixture-provider","commands":{"install":{"argv":["sh","-c","sleep 5"]}}}}"#,
            )
            .expect("provider manifest");
            let started = Instant::now();
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &hydration_policy(
                    Arc::new(AtomicBool::new(true)),
                    Arc::new(Mutex::new(Vec::new())),
                ),
            )
            .expect("cancelled hydration outcome");

            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::Cancelled
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        });
    }

    #[test]
    fn cancellation_keeps_provider_work_caller_owned() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let policy = hydration_policy(Arc::clone(&cancelled), Arc::new(Mutex::new(Vec::new())));
        let release_for_operation = Arc::clone(&release);
        let completed = Arc::new(AtomicBool::new(false));
        let completed_for_operation = Arc::clone(&completed);
        let started = Instant::now();
        let canceller = std::thread::spawn({
            let cancelled = Arc::clone(&cancelled);
            move || {
                std::thread::sleep(Duration::from_millis(25));
                cancelled.store(true, Ordering::SeqCst);
            }
        });
        let result = run_with_hydration_deadline(
            &policy,
            Instant::now() + Duration::from_secs(2),
            move |control| {
                let (lock, wake) = &*release_for_operation;
                let mut released = lock.lock().expect("lock release");
                while !*released {
                    let (next, _) = wake
                        .wait_timeout(released, Duration::from_millis(10))
                        .expect("wait release");
                    released = next;
                    if control.is_cancelled() {
                        completed_for_operation.store(true, Ordering::SeqCst);
                        return Ok(());
                    }
                }
                Ok(())
            },
        )
        .expect("discovery cancellation result");
        canceller.join().expect("canceller");
        assert!(result.is_none());
        assert!(completed.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_millis(500));
        let (lock, wake) = &*release;
        *lock.lock().expect("lock release") = true;
        wake.notify_one();
    }

    #[cfg(unix)]
    #[test]
    fn hydration_timeout_is_one_budget_across_reusable_state_and_install() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{
                    "provider":"fixture-provider",
                    "commands":{
                        "reusable":{
                            "argv":["sh","-c","sleep 0.08; exit 1"],
                            "reusable_reason":"fixture_state_matches",
                            "stale_reason":"fixture_state_differs"
                        },
                        "install":{"argv":["sh","-c","sleep 0.08; printf ready > prepared.state"]}
                    },
                    "outputs":[{"path":"prepared.state","kind":"file"}]
                }}"#,
            )
            .expect("provider manifest");
            let started = Instant::now();
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &DependencyHydrationPolicy {
                    timeout: Duration::from_millis(120),
                    no_progress_timeout: Duration::from_secs(1),
                    heartbeat_interval: Duration::from_millis(10),
                    is_cancelled: Arc::new(|| false),
                    on_progress: Arc::new(|_| {}),
                    ..Default::default()
                },
            )
            .expect("bounded hydration outcome");

            assert_eq!(outcomes.len(), 1);
            assert_eq!(
                outcomes[0].termination,
                DependencyHydrationTermination::TimedOut
            );
            // The rejected implementation took about 1.14s here because its
            // reaping grace began after the 120ms operation budget.
            assert!(started.elapsed() < Duration::from_millis(900));
        });
    }

    #[cfg(unix)]
    #[test]
    fn hydration_commands_run_under_the_declared_environment() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{
                    "provider":"fixture-provider",
                    "commands":{
                        "install":{"argv":["/bin/sh","-c","printf '%s|%s|%s' \"$GATE_MARKER\" \"${GATE_REMOVED-unset}\" \"$CI\" > prepared.state"]}
                    },
                    "outputs":[{"path":"prepared.state","kind":"file"}]
                }}"#,
            )
            .expect("provider manifest");
            let mut environment = DependencyHydrationEnvironment::default();
            environment
                .set
                .insert("GATE_MARKER".to_string(), "gate-env".to_string());
            environment.remove.push("GATE_REMOVED".to_string());
            // The removed variable must not survive from the parent process.
            let _removed = crate::test_support::EnvVarGuard::set("GATE_REMOVED", "leaked");
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &DependencyHydrationPolicy {
                    environment,
                    ..DependencyHydrationPolicy::default()
                },
            )
            .expect("hydration outcome");

            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, DependencyHydrationStatus::Succeeded);
            assert_eq!(
                std::fs::read_to_string(root.path().join("prepared.state")).expect("state"),
                "gate-env|unset|true"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn hydration_evidence_redacts_declared_command_secrets() {
        crate::test_support::with_isolated_home(|_| {
            let root = tempfile::tempdir().expect("provider workspace");
            homeboy_test_support::write_executable(
                root.path().join("install-fixture"),
                "#!/bin/sh\nprintf 'fixture-secret-value'\nprintf ready > prepared.state\n",
                0o755,
            )
            .expect("fixture installer");

            std::fs::write(
                root.path().join("homeboy.json"),
                r#"{"id":"fixture-deps","deps":{
                    "provider":"fixture-provider",
                    "commands":{"install":{"argv":["./install-fixture","--token","fixture-secret-value"]}},
                    "outputs":[{"path":"prepared.state","kind":"file"}]
                }}"#,
            )
            .expect("provider manifest");
            let outcomes = hydrate_declared_dependencies(
                root.path(),
                "fixture",
                ".",
                &hydration_policy(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(Mutex::new(Vec::new())),
                ),
            )
            .expect("redacted hydration evidence");
            let evidence = serde_json::to_string(&outcomes).unwrap();

            assert!(!evidence.contains("fixture-secret-value"));
            assert!(evidence.contains("[REDACTED]"));
        });
    }
}
