use std::collections::{HashMap, HashSet};
use std::path::Path;

use homeboy_core::component::{self, Component};
use homeboy_core::error::{Error, Result};
use homeboy_core::extension;
use homeboy_core::git;
use homeboy_core::plan::{HomeboyPlan, PlanKind, PlanStep, PlanStepStatus, PlanValues};
use homeboy_core::project::{self, Project};
use homeboy_core::server::SshClient;
use homeboy_version::version;

use super::types::{
    compare_deployed_versions, ComponentStatus, DeployConfig, ReleaseState, ReleaseStateBuckets,
    ReleaseStateStatus,
};
use super::version_overrides::fetch_remote_versions_for_project;

pub(super) fn calculate_directory_size(path: &Path) -> std::io::Result<u64> {
    let mut total_size = 0;

    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let entry_path = entry.path();

            if entry_path.is_dir() {
                total_size += calculate_directory_size(&entry_path)?;
            } else {
                total_size += entry.metadata()?.len();
            }
        }
    } else {
        total_size = path.metadata()?.len();
    }

    Ok(total_size)
}

/// Format bytes into human-readable format.
pub(super) fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit_index = 0;

    while size >= 1024.0 && unit_index < UNITS.len() - 1 {
        size /= 1024.0;
        unit_index += 1;
    }

    if unit_index == 0 {
        format!("{} {}", size as u64, UNITS[unit_index])
    } else {
        format!("{:.1} {}", size, UNITS[unit_index])
    }
}

// =============================================================================
// Helper Functions
// =============================================================================

/// Components selected for deploy or package preview, plus the remote versions
/// planning already probed (only `--outdated` probes them).
pub(super) struct PlannedComponents {
    pub(crate) components: Vec<Component>,
    /// Non-shipping rows retained only for a complete release package preview.
    pub(crate) preview_only: HashMap<String, String>,
    pub(crate) remote_versions: Option<HashMap<String, String>>,
}

/// Plan which components to deploy based on config flags.
pub(super) fn plan_components(
    config: &DeployConfig,
    all_components: &[Component],
    skipped_component_ids: &[String],
    project: &Project,
    base_path: &str,
    client: &SshClient,
    command_versions: &crate::command_target::CommandTargets,
) -> Result<PlannedComponents> {
    let plan = plan_component_deploys(
        config,
        all_components,
        skipped_component_ids,
        project,
        base_path,
        client,
        command_versions,
    );
    validate_deploy_plan(config, &plan)?;

    let mut preview_only = HashMap::new();
    let components = if super::release_source::previews_release_packages(project, config) {
        plan.plan
            .steps
            .iter()
            .filter_map(|step| {
                let id = step.input_as::<String>("component_id")?;
                let component = plan.components.get(&id)?;
                match step.status {
                    PlanStepStatus::Ready => Some(component.clone()),
                    PlanStepStatus::Skipped
                        if super::release_source::uses_release_package(component) =>
                    {
                        preview_only.insert(id, step.skip_reason.clone().unwrap_or_default());
                        Some(component.clone())
                    }
                    _ => None,
                }
            })
            .collect()
    } else {
        plan.ready_components()
    };
    Ok(PlannedComponents {
        components,
        preview_only,
        remote_versions: plan.remote_versions,
    })
}

pub(super) struct DeployComponentPlan {
    pub(crate) plan: HomeboyPlan,
    components: HashMap<String, Component>,
    remote_versions: Option<HashMap<String, String>>,
}

impl DeployComponentPlan {
    /// Whether any component was resolved far enough to be compared.
    ///
    /// Distinguishes "compared everything, nothing is behind" from "resolved
    /// nothing, so there was nothing to compare" — outcomes that otherwise
    /// both surface as an empty ready set (#14813).
    pub(super) fn has_resolved_components(&self) -> bool {
        !self.components.is_empty()
    }

    pub(super) fn ready_components(&self) -> Vec<Component> {
        self.plan
            .steps
            .iter()
            .filter(|step| step.status == PlanStepStatus::Ready)
            .filter_map(|step| step.input_as::<String>("component_id"))
            .filter_map(|component_id| self.components.get(&component_id).cloned())
            .collect()
    }
}

pub(super) fn plan_component_deploys(
    config: &DeployConfig,
    all_components: &[Component],
    skipped_component_ids: &[String],
    project: &Project,
    base_path: &str,
    client: &SshClient,
    command_versions: &crate::command_target::CommandTargets,
) -> DeployComponentPlan {
    let components = all_components
        .iter()
        .map(|component| (component.id.clone(), component.clone()))
        .collect::<HashMap<_, _>>();
    let mut steps = Vec::new();
    let mut probed_remote_versions = None;

    if !config.component_ids.is_empty() {
        for component_id in &config.component_ids {
            if components.contains_key(component_id) {
                steps.push(
                    deploy_step(component_id, PlanStepStatus::Ready, "explicitly_selected").build(),
                );
            } else if skipped_component_ids.contains(component_id) {
                steps.push(
                    deploy_step(component_id, PlanStepStatus::Disabled, "non_deployable")
                        .skip_reason("Non-deployable component (no artifact/deploy strategy)")
                        .build(),
                );
            } else {
                steps.push(
                    deploy_step(component_id, PlanStepStatus::Missing, "missing")
                        .missing(vec![component_id.clone()])
                        .skip_reason("Unknown requested component")
                        .build(),
                );
            }
        }

        return DeployComponentPlan {
            plan: deploy_plan("component_ids", config, steps),
            components,
            remote_versions: None,
        };
    } else if config.check {
        steps.extend(
            all_components.iter().map(|component| {
                deploy_step(&component.id, PlanStepStatus::Ready, "check").build()
            }),
        );
    } else if config.all {
        steps.extend(all_components.iter().map(|component| {
            deploy_step(&component.id, PlanStepStatus::Ready, "all_selected").build()
        }));
    } else if config.outdated {
        let remote_versions =
            fetch_remote_versions_for_project(all_components, Some(project), base_path, client)
                .versions;
        steps.extend(plan_outdated_steps(
            all_components,
            &remote_versions,
            command_versions,
        ));
        probed_remote_versions = Some(remote_versions);
    } else if config.behind_upstream {
        let mut git_probe_cache = GitProbeCache::default();
        for component in all_components {
            let behind_upstream = git_probe_cache.component_is_behind_upstream(component);
            let mut step = deploy_step(
                &component.id,
                if behind_upstream {
                    PlanStepStatus::Ready
                } else {
                    PlanStepStatus::Skipped
                },
                "behind_upstream",
            )
            .output_value("behind_upstream", serde_json::json!(behind_upstream));
            if !behind_upstream {
                step = step.skip_reason("Component is not behind upstream");
            }
            steps.push(step.build());
        }
    } else {
        steps.push(
            homeboy_core::plan::PlanStepBuilder::new(
                "deploy.selection",
                "deploy_selection",
                PlanStepStatus::Missing,
            )
            .missing(vec![
                "component IDs".to_string(),
                "--all".to_string(),
                "--outdated".to_string(),
                "--behind-upstream".to_string(),
                "--check".to_string(),
            ])
            .skip_reason("No deploy selection provided")
            .build(),
        );
    }

    DeployComponentPlan {
        plan: deploy_plan(selection_mode(config), config, steps),
        components,
        remote_versions: probed_remote_versions,
    }
}

/// The version to compare for `--outdated`, and for reporting "local
/// version" generally: the component's actual configured version when a
/// checkout is available, or — for a component resolved without one — the
/// version implied by its GitHub repository's latest release tag (#14782).
///
/// A release-materialized component has no source tree to read
/// `version_targets` from at all, so its "local" version is defined by the
/// same release-tag authority `--outdated` is asking about in the first
/// place. A component with a checkout always uses the ordinary path; this is
/// a fallback consulted only when that path finds nothing.
pub(super) fn local_deploy_version(component: &Component) -> Option<String> {
    version::get_component_version(component).or_else(|| {
        homeboy_version::checkout_less_release_version(component)
            .ok()
            .flatten()
    })
}

pub(super) fn plan_outdated_steps(
    all_components: &[Component],
    remote_versions: &HashMap<String, String>,
    command_versions: &crate::command_target::CommandTargets,
) -> Vec<PlanStep> {
    all_components
        .iter()
        .map(|component| {
            let local_version = command_versions
                .get(&component.id)
                .map(|target| target.version.clone())
                .or_else(|| local_deploy_version(component));
            let remote_version = remote_versions.get(&component.id).cloned();
            let version_status =
                compare_deployed_versions(local_version.as_deref(), remote_version.as_deref());
            let needs_update = version_status.requires_deploy();
            let status = if needs_update {
                PlanStepStatus::Ready
            } else {
                PlanStepStatus::Skipped
            };
            let mut step = deploy_step(&component.id, status, "outdated").output_value(
                "component_status",
                serde_json::to_value(&version_status).expect("component status serializes"),
            );
            if let Some(version) = local_version {
                step = step.output_value("local_version", serde_json::json!(version));
            }
            if let Some(version) = remote_version {
                step = step.output_value("remote_version", serde_json::json!(version));
            }
            if !needs_update {
                step = step.skip_reason(match version_status {
                    ComponentStatus::UpToDate => "Component is up to date",
                    ComponentStatus::BehindRemote => {
                        "Remote deployment is newer than configured source"
                    }
                    ComponentStatus::Unknown => "Component version comparison is unknown",
                    _ => "Component does not need an update",
                });
            }
            step.build()
        })
        .collect()
}

fn validate_deploy_plan(config: &DeployConfig, plan: &DeployComponentPlan) -> Result<()> {
    if !config.component_ids.is_empty() {
        let non_deployable = plan
            .plan
            .steps
            .iter()
            .filter(|step| step.status == PlanStepStatus::Disabled)
            .filter_map(|step| step.input_as::<String>("component_id"))
            .collect::<Vec<_>>();
        let unknown = plan
            .plan
            .steps
            .iter()
            .filter(|step| step.status == PlanStepStatus::Missing)
            .filter_map(|step| step.input_as::<String>("component_id"))
            .collect::<Vec<_>>();

        if !unknown.is_empty() || !non_deployable.is_empty() {
            let mut details = Vec::new();
            details.extend(unknown);
            if !non_deployable.is_empty() {
                details.push(format!(
                    "Non-deployable components (no artifact/deploy strategy): {}",
                    non_deployable.join(", ")
                ));
            }

            return Err(Error::validation_invalid_argument(
                "componentIds",
                "Invalid component selection",
                None,
                Some(details),
            ));
        }

        if plan.ready_components().is_empty() {
            return Err(empty_selection_error(
                "componentIds",
                "No components selected",
            ));
        }

        if !config.check {
            validate_deploy_together_selection(plan)?;
        }

        return Ok(());
    }

    if config.outdated && plan.ready_components().is_empty() {
        // Nothing to deploy is the *healthy* steady state for a polling
        // caller: it compared every component against its latest release and
        // found the server already current. Failing here made an unattended
        // `--outdated` loop permanently red on success and indistinguishable
        // from a real fault (#14813).
        //
        // The genuinely bad case is a pass where nothing could be *resolved* —
        // every component skipped, so no comparison happened at all. That must
        // still fail loudly, because silently reporting "nothing to do" while
        // the server drifts is the one outcome an automated deploy loop cannot
        // recover from.
        if plan.has_resolved_components() {
            homeboy_core::log_status!(
                "deploy",
                "No outdated components: every component matches its latest release"
            );
            return Ok(());
        }
        return Err(empty_selection_error(
            "outdated",
            "No components could be resolved, so nothing was compared. This is not an up-to-date network",
        ));
    }

    if config.behind_upstream && plan.ready_components().is_empty() {
        return Err(Error::validation_invalid_argument(
            "behind_upstream",
            "No components behind upstream found",
            None,
            None,
        ));
    }

    if !config.check {
        validate_deploy_together_selection(plan)?;
    }

    if plan
        .plan
        .steps
        .iter()
        .any(|step| step.kind == "deploy_selection" && step.status == PlanStepStatus::Missing)
    {
        return Err(Error::validation_missing_argument(vec![
            "component IDs, --all, --outdated, --behind-upstream, or --check".to_string(),
        ]));
    }

    Ok(())
}

fn validate_deploy_together_selection(plan: &DeployComponentPlan) -> Result<()> {
    let selected = plan
        .ready_components()
        .into_iter()
        .map(|component| component.id)
        .collect::<HashSet<_>>();
    if selected.is_empty() {
        return Ok(());
    }

    let mut graph = plan
        .components
        .keys()
        .map(|id| (id.clone(), HashSet::<String>::new()))
        .collect::<HashMap<_, _>>();

    for component in plan.components.values() {
        for companion in &component.deploy_together {
            if companion == &component.id {
                continue;
            }
            graph
                .entry(component.id.clone())
                .or_default()
                .insert(companion.clone());
            graph
                .entry(companion.clone())
                .or_default()
                .insert(component.id.clone());
        }
    }

    let mut visited = HashSet::new();
    let mut violations = Vec::new();

    for component_id in graph.keys() {
        if visited.contains(component_id) {
            continue;
        }

        let mut stack = vec![component_id.clone()];
        let mut group = HashSet::new();
        while let Some(id) = stack.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            group.insert(id.clone());
            if let Some(neighbors) = graph.get(&id) {
                for neighbor in neighbors {
                    if !visited.contains(neighbor) {
                        stack.push(neighbor.clone());
                    }
                }
            }
        }

        if group.len() <= 1 || group.is_disjoint(&selected) || group.is_subset(&selected) {
            continue;
        }

        let mut selected_members = group.intersection(&selected).cloned().collect::<Vec<_>>();
        let mut missing_members = group.difference(&selected).cloned().collect::<Vec<_>>();
        selected_members.sort();
        missing_members.sort();
        violations.push(format!(
            "Selected [{}] without deploy-together component(s) [{}]",
            selected_members.join(", "),
            missing_members.join(", ")
        ));
    }

    if violations.is_empty() {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "deploy_together",
        "Deploy selection omits coupled components",
        None,
        Some(violations),
    ))
}

fn deploy_plan(mode: &str, config: &DeployConfig, steps: Vec<PlanStep>) -> HomeboyPlan {
    HomeboyPlan::builder_for_description(PlanKind::Deploy, mode)
        .mode(mode)
        .inputs(
            PlanValues::new()
                .json("component_ids", &config.component_ids)
                .bool("all", config.all)
                .bool("outdated", config.outdated)
                .bool("behind_upstream", config.behind_upstream)
                .bool("dry_run", config.dry_run)
                .bool("check", config.check),
        )
        .steps(steps)
        .summarize_disabled_as_skipped()
        .build()
}

fn deploy_step(
    component_id: &str,
    status: PlanStepStatus,
    selection_reason: &str,
) -> homeboy_core::plan::PlanStepBuilder {
    homeboy_core::plan::PlanStepBuilder::new(
        format!("deploy.{component_id}"),
        "deploy_component",
        status,
    )
    .label(format!("Deploy {component_id}"))
    .scope(vec![component_id.to_string()])
    .input_value("component_id", serde_json::json!(component_id))
    .input_value("selection_reason", serde_json::json!(selection_reason))
}

fn selection_mode(config: &DeployConfig) -> &'static str {
    if !config.component_ids.is_empty() {
        "component_ids"
    } else if config.check {
        "check"
    } else if config.all {
        "all"
    } else if config.outdated {
        "outdated"
    } else if config.behind_upstream {
        "behind_upstream"
    } else {
        "missing_selection"
    }
}

fn empty_selection_error(field: &str, message: &str) -> Error {
    Error::validation_invalid_argument(field, message, None, None)
}

#[derive(Default)]
pub(super) struct GitProbeCache {
    behind_upstream: HashMap<String, bool>,
    default_remote_branch: HashMap<String, Option<String>>,
    fetched_origin: HashSet<String>,
}

impl GitProbeCache {
    fn component_is_detached(&mut self, component: &Component) -> bool {
        if component.is_file_component() {
            return false;
        }

        component_git_root(component).is_some_and(|git_root| {
            homeboy_core::git::output_optional(Path::new(&git_root), &["branch", "--show-current"])
                .is_none()
        })
    }

    fn component_is_behind_upstream(&mut self, component: &Component) -> bool {
        if component.is_file_component() {
            return false;
        }

        let Some(git_root) = component_git_root(component) else {
            return false;
        };

        if let Some(behind_upstream) = self.behind_upstream.get(&git_root) {
            return *behind_upstream;
        }

        let behind_upstream = matches!(git::fetch_and_get_behind_count(&git_root), Ok(Some(_)));
        self.behind_upstream
            .insert(git_root.clone(), behind_upstream);

        behind_upstream
    }

    fn component_is_behind_default_branch(&mut self, component: &Component) -> bool {
        if component.is_file_component() {
            return false;
        }

        let Some(git_root) = component_git_root(component) else {
            return false;
        };

        let path = Path::new(&git_root);
        if homeboy_core::git::output_optional(path, &["rev-parse", "--abbrev-ref", "@{upstream}"])
            .is_some()
        {
            return false;
        }

        let Some(default_branch) = self.default_remote_branch(&git_root) else {
            return false;
        };

        homeboy_core::git::output_optional(
            path,
            &[
                "rev-list",
                "--left-only",
                "--count",
                &format!("{default_branch}...HEAD"),
            ],
        )
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|count| count > 0)
    }

    fn default_remote_branch(&mut self, git_root: &str) -> Option<String> {
        if let Some(default_branch) = self.default_remote_branch.get(git_root) {
            return default_branch.clone();
        }

        self.fetch_origin(git_root);
        let default_branch = git::default_remote_branch(Path::new(git_root));
        self.default_remote_branch
            .insert(git_root.to_string(), default_branch.clone());

        default_branch
    }

    fn fetch_origin(&mut self, git_root: &str) {
        if self.fetched_origin.insert(git_root.to_string()) {
            fetch_default_remote(Path::new(git_root));
        }
    }
}

fn component_git_root(component: &Component) -> Option<String> {
    git::get_git_root(&component.local_path).ok()
}

pub(super) fn calculate_component_status_with_git_cache(
    component: &Component,
    remote_versions: &HashMap<String, String>,
    git_probe_cache: &mut GitProbeCache,
) -> ComponentStatus {
    let local_version = version::get_component_version(component);
    let remote_version = remote_versions.get(&component.id);

    let version_status =
        compare_deployed_versions(local_version.as_deref(), remote_version.map(String::as_str));

    if !matches!(version_status, ComponentStatus::UpToDate) {
        return version_status;
    }

    if git_probe_cache.component_is_behind_upstream(component) {
        return ComponentStatus::BehindUpstream;
    }

    if git_probe_cache.component_is_detached(component)
        || git_probe_cache.component_is_behind_default_branch(component)
    {
        return ComponentStatus::SourceStale;
    }

    version_status
}

fn fetch_default_remote(path: &Path) {
    let remote = git::resolve_default_remote(path);
    let _ = git::fetch_remote_tracking_refs_until(
        path,
        &["fetch", "--quiet", &remote],
        "git fetch deploy planning remote",
        &[],
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    );
}

/// Calculate release state for a component.
/// Returns commit count since last version tag and uncommitted changes status.
pub fn calculate_release_state(component: &Component) -> Option<ReleaseState> {
    let path = &component.local_path;

    let current_version = version::read_component_version(component)
        .ok()
        .map(|info| info.version);

    let tag_prefix = homeboy_version::component_tag_prefix(component)
        .ok()
        .flatten();
    let baseline = git::detect_baseline_with_version_and_tag_prefix(
        path,
        current_version.as_deref(),
        tag_prefix.as_deref(),
    )
    .ok()?;

    calculate_release_state_from_baseline(component, &baseline)
}

/// Calculate release state from an already-resolved baseline.
///
/// Status/dashboard callers batch baseline detection separately so repeated
/// component probes do not repeat the same tag fetch and baseline discovery.
pub(crate) fn calculate_release_state_from_baseline(
    component: &Component,
    baseline: &git::BaselineInfo,
) -> Option<ReleaseState> {
    let path = &component.local_path;

    let commits = git::get_commits_since_tag(path, baseline.reference.as_deref())
        .ok()
        .unwrap_or_default();

    // Categorize commits into code vs docs-only
    let counts = git::categorize_commits(path, &commits);

    let uncommitted = git::get_uncommitted_changes(path)
        .ok()
        .map(|u| u.has_changes)
        .unwrap_or(false);

    Some(ReleaseState {
        commits_since_version: counts.total,
        code_commits: counts.code,
        docs_only_commits: counts.docs_only,
        has_uncommitted_changes: uncommitted,
        baseline_ref: baseline.reference.clone(),
        baseline_warning: baseline.warning.clone(),
    })
}

pub(crate) fn classify_release_state(state: Option<&ReleaseState>) -> ReleaseStateStatus {
    state
        .map(ReleaseState::status)
        .unwrap_or(ReleaseStateStatus::Unknown)
}

pub(crate) fn bucket_release_states<'a, I>(components: I) -> ReleaseStateBuckets
where
    I: IntoIterator<Item = (&'a str, Option<&'a ReleaseState>)>,
{
    let mut buckets = ReleaseStateBuckets::default();

    for (component_id, state) in components {
        match classify_release_state(state) {
            ReleaseStateStatus::Uncommitted => {
                buckets.has_uncommitted.push(component_id.to_string())
            }
            ReleaseStateStatus::NeedsRelease => {
                buckets.needs_release.push(component_id.to_string())
            }
            ReleaseStateStatus::DocsOnly => buckets.docs_only.push(component_id.to_string()),
            ReleaseStateStatus::Clean => buckets.ready_to_deploy.push(component_id.to_string()),
            ReleaseStateStatus::Unknown => buckets.unknown.push(component_id.to_string()),
        }
    }

    buckets
}

/// A component skipped during loading that needs a result row.
pub(super) struct SkippedComponent {
    pub(crate) id: String,
    pub(crate) skip_reason: super::types::SkipReason,
    pub(crate) reason: String,
}

/// Result of loading project components for deploy.
pub(super) struct LoadedComponents {
    pub(crate) deployable: Vec<Component>,
    /// Resolved path claimants, including peers outside an explicit selection.
    pub(crate) path_claimants: Vec<Component>,
    /// Bundled and retired components, omitted from result rows.
    pub(crate) skipped: Vec<String>,
    pub(crate) reported_skips: Vec<SkippedComponent>,
}

pub(super) fn load_project_components_with_projection(
    project: &Project,
    requested_ids: &[String],
    check: bool,
    projection: Option<&super::types::PreparedDeployProjection>,
) -> Result<LoadedComponents> {
    let mut path_claimants = Vec::new();
    let mut deployable = Vec::new();
    let mut skipped = Vec::new();
    let mut reported_skips = Vec::new();
    let standalone_snapshot = project::StandaloneComponentConfigSnapshot::load();

    // Resolution of a checkout-less component is GitHub round trips, so each
    // owner attachment resolves concurrently; results keep attachment order.
    let owners: Vec<_> = project
        .components
        .iter()
        .filter(|attachment| project.remote_path_owner(&attachment.id) == attachment.id)
        .collect();
    let resolved = crate::parallel::map_bounded(
        owners,
        crate::parallel::COMPONENT_RESOLUTION_CONCURRENCY,
        |attachment| {
            let resolved = resolve_project_component(
                project,
                &attachment.id,
                Some(&standalone_snapshot),
                projection,
            );
            (attachment, resolved)
        },
    );

    for (attachment, resolved) in resolved {
        let is_requested = requested_ids.is_empty() || requested_ids.contains(&attachment.id);

        // `resolve_project_component` tries every fallback it has — a
        // projected source, an on-disk checkout, and (#14782) a checkout-less
        // GitHub Release materialization — before it fails. A failure here
        // therefore means the component genuinely cannot be resolved on this
        // host: no checkout, and either no `remote_url`, a non-GitHub
        // `remote_url`, or a GitHub repository with no releases (or no
        // `homeboy.json` reachable from one, e.g. a monorepo subdirectory).
        //
        // A previous version of this gate asked a *different*, eligibility-blind
        // question — "does a local_path exist?" — before resolution ever ran,
        // which meant `--check` could never reach the checkout-less fallback at
        // all (#14813). Attempting resolution first and only branching on its
        // outcome is what makes this agree with the named-component and
        // `--outdated` paths, which already call the same resolver.
        //
        // In a project-wide read-only-ish pass (`--check`/`--outdated`) an
        // unresolvable component is a fact about *that one component*, not a
        // reason to abort the status of every other one (#12214) — report it as
        // a scoped skip, the same skip-and-warn contract a missing extension
        // already uses (#4587), instead of hiding every other component's
        // status behind one component's failure. A mutating or explicitly
        // targeted deploy still fails closed.
        let mut loaded = match resolved {
            Ok(component) => component,
            Err(_) if !is_requested => continue,
            Err(error) if check => {
                let reason = crate::content_manifest::diagnostic_text(&error);
                homeboy_core::log_status!(
                    "deploy",
                    "Skipping '{}' in check mode: {}",
                    attachment.id,
                    reason
                );
                reported_skips.push(SkippedComponent {
                    id: attachment.id.clone(),
                    skip_reason: super::types::SkipReason::from_error(&error),
                    reason,
                });
                continue;
            }
            Err(error) => return Err(error),
        };

        if loaded.is_active_lifecycle() {
            path_claimants.push(loaded.clone());
        }
        if !is_requested {
            continue;
        }

        // Bundled/retired components are not standalone deploy targets.
        // Skip them before extension validation and artifact resolution so they
        // never appear as deploy obligations or `--outdated` drift. Their
        // version tracks the host component (when bundled) or is moot (retired).
        if !loaded.is_active_lifecycle() {
            let reason = loaded
                .lifecycle_suppression_reason()
                .unwrap_or_else(|| "Component is not an active deploy target".to_string());
            homeboy_core::log_status!("deploy", "Skipping '{}': {}", loaded.id, reason);
            skipped.push(loaded.id.clone());
            continue;
        }

        let uses_build_artifact = loaded.deploy_config().uses_build_artifact();
        if loaded.deploy_config().is_command_deploy() {
            loaded.build_artifact = None;
        }

        // Resolve effective artifact (component value OR extension pattern).
        //
        // Skipped for strategies that ignore the build artifact entirely — they
        // must not be blocked by an artifact-ownership conflict they never
        // consult. For everyone else, two linked extensions declaring different
        // `artifact_pattern`s is now a hard error instead of a HashMap-order coin
        // flip that deployed a different artifact on different runs (#10281).
        // It is reported like a missing extension: fatal for a component the
        // operator actually asked to deploy, skip-and-warn otherwise, so one
        // misconfigured component cannot poison a whole project-wide pass (#4587).
        //
        // A component's `extensions` map legitimately mixes an artifact-pattern
        // provider with build/test/lint toolchains a release-asset deploy never
        // invokes (#244) — `resolve_artifact` already skips any extension that
        // fails to load, so an uninstalled toolchain extension is invisible to
        // it as long as some other installed extension resolves the pattern.
        // Deploy therefore requires only the extensions it actually needs to
        // obtain and deliver the artifact, not every extension the component
        // declares: extension *installation* is checked only when resolution
        // genuinely comes up empty, turning that into an actionable "missing
        // extension" diagnosis instead of gating on the full declared set.
        let effective_artifact = if !uses_build_artifact {
            None
        } else {
            match component::resolve_artifact(&loaded) {
                Ok(Some(artifact)) => Some(artifact),
                Ok(None) => {
                    if let Err(err) = extension::resolve::validate_required_extensions(&loaded) {
                        if check {
                            // Read-only diff: a missing extension must not poison the whole
                            // pass. Skip-and-warn so operators still see the diff for the
                            // components they actually care about (see issue #4587).
                            let reason = missing_extension_reason(&err);
                            homeboy_core::log_status!(
                                "deploy",
                                "Skipping '{}' in check mode: {}",
                                loaded.id,
                                reason
                            );
                            reported_skips.push(SkippedComponent {
                                id: loaded.id.clone(),
                                skip_reason: super::types::SkipReason::Misconfigured,
                                reason,
                            });
                            continue;
                        }

                        return Err(err);
                    }

                    None
                }
                Err(err) => {
                    if !check {
                        return Err(err);
                    }
                    let reason = err.message.clone();
                    homeboy_core::log_status!("deploy", "Skipping '{}': {}", loaded.id, reason);
                    reported_skips.push(SkippedComponent {
                        id: loaded.id.clone(),
                        skip_reason: super::types::SkipReason::from_error(&err),
                        reason,
                    });
                    continue;
                }
            }
        };

        match effective_artifact {
            Some(artifact) => {
                let resolved_artifact =
                    homeboy_core::paths::resolve_path_string(&loaded.local_path, &artifact);
                loaded.build_artifact = Some(resolved_artifact);
                deployable.push(loaded);
            }
            None if !uses_build_artifact => deployable.push(loaded),
            None => {
                reported_skips.push(artifactless_skip(
                    &loaded,
                    standalone_snapshot.get(&loaded.id),
                ));
            }
        }
    }

    Ok(LoadedComponents {
        deployable,
        path_claimants,
        skipped,
        reported_skips,
    })
}

fn artifactless_skip(component: &Component, registry: Option<&Component>) -> SkippedComponent {
    use super::types::SkipReason;

    let mut discarded = Vec::new();
    if let Some(registry) = registry {
        for (field, missing) in [
            (
                "deploy_strategy",
                registry.deploy_strategy.is_some() && component.deploy_strategy.is_none(),
            ),
            (
                "command_deploy",
                registry.command_deploy.is_some() && component.command_deploy.is_none(),
            ),
            (
                "git_deploy",
                registry.git_deploy.is_some() && component.git_deploy.is_none(),
            ),
        ] {
            if missing {
                discarded.push(field);
            }
        }
    }

    let mut reason = "No artifact or deploy strategy is configured".to_string();
    let skip_reason = if discarded.is_empty() {
        SkipReason::NotDeployable
    } else {
        reason.push_str(&format!(
            "; standalone registry deploy settings were discarded: {}. Configure them in the project's component_overrides.",
            discarded.join(", ")
        ));
        SkipReason::Misconfigured
    };
    SkippedComponent {
        id: component.id.clone(),
        skip_reason,
        reason,
    }
}

/// The prepared-projection source for a component, when one exists.
///
/// A projected source is a caller-supplied materialization that stands in for
/// the attachment's on-disk checkout, so callers that would otherwise read
/// `local_path` must consult this first.
pub(super) fn projected_component<'a>(
    project: &Project,
    component_id: &str,
    projection: Option<&'a super::types::PreparedDeployProjection>,
) -> Option<&'a Component> {
    let projection = projection?;
    projection
        .components
        .get(&format!("{}:{component_id}", project.id))
        .or_else(|| projection.components.get(component_id))
}

pub(super) fn resolve_project_component(
    project: &Project,
    component_id: &str,
    standalone_snapshot: Option<&project::StandaloneComponentConfigSnapshot>,
    projection: Option<&super::types::PreparedDeployProjection>,
) -> Result<Component> {
    let snapshot_key = format!("{}:{component_id}", project.id);
    let Some(source) = projected_component(project, component_id, projection) else {
        return project::resolve_project_component_with_standalone_snapshot(
            project,
            component_id,
            standalone_snapshot,
        );
    };
    let attachment = project
        .components
        .iter()
        .find(|attachment| attachment.id == component_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "components",
                format!(
                    "Project '{}' has no attached component '{}'",
                    project.id, component_id
                ),
                Some(project.id.clone()),
                None,
            )
        })?;

    if projection.is_some_and(|projection| projection.components.contains_key(&snapshot_key)) {
        return Ok(source.clone());
    }
    let mut component = source.clone();
    if let Some(remote_path) = attachment
        .remote_path
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    {
        component.remote_path = remote_path.to_string();
    }
    Ok(project::apply_component_overrides(&component, project))
}

/// Build a concise, operator-facing reason string from a missing-extension error.
///
/// Prefers the list of missing extension IDs from the error details
/// (`skipped: missing extension <id>`), falling back to the full error message.
fn missing_extension_reason(err: &homeboy_core::error::Error) -> String {
    if let Some(missing) = err
        .details
        .get("missing_extensions")
        .and_then(|v| v.as_array())
    {
        let ids: Vec<String> = missing
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if !ids.is_empty() {
            let label = if ids.len() == 1 {
                "extension"
            } else {
                "extensions"
            };
            return format!("missing {} {}", label, ids.join(", "));
        }
    }
    format!("missing required extension ({})", err.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DeployConfig, PreparedDeployProjection};
    use homeboy_core::component::VersionTarget;
    use homeboy_core::project::Project;
    use homeboy_core::server::SshClient;
    use tempfile::TempDir;

    use homeboy_test_support::git::run as run_git;

    fn init_source_repo(path: &Path) {
        run_git(path, &["init", "-q", "-b", "main"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["config", "user.name", "Test"]);
        std::fs::write(path.join("component.txt"), "v1\n").expect("write v1");
        run_git(path, &["add", "component.txt"]);
        run_git(path, &["commit", "-q", "-m", "initial"]);
    }

    fn commit_upstream_change(path: &Path) {
        std::fs::write(path.join("component.txt"), "v2\n").expect("write v2");
        run_git(path, &["add", "component.txt"]);
        run_git(path, &["commit", "-q", "-m", "upstream"]);
    }

    fn clone_repo(source: &Path, target: &Path) {
        homeboy_test_support::git::run(
            source,
            &[
                "clone",
                "-q",
                source.to_str().expect("source path"),
                target.to_str().expect("target path"),
            ],
        );
    }

    fn component(id: &str, path: &Path) -> Component {
        Component::new(
            id.to_string(),
            path.to_string_lossy().to_string(),
            String::new(),
            None,
        )
    }

    #[test]
    fn prepared_projection_preserves_source_paths_for_multiple_components_and_rebinds_targets() {
        let source_a = Component {
            id: "a".to_string(),
            local_path: "/release/a".to_string(),
            remote_path: "source/a".to_string(),
            ..Default::default()
        };
        let source_b = Component {
            id: "b".to_string(),
            local_path: "/release/b".to_string(),
            remote_path: "source/b".to_string(),
            ..Default::default()
        };
        let projection = PreparedDeployProjection {
            components: [("a".to_string(), source_a), ("b".to_string(), source_b)]
                .into_iter()
                .collect(),
            control_plane: None,
        };
        let project = Project {
            id: "target".to_string(),
            components: vec![
                homeboy_core::project::ProjectComponentAttachment {
                    id: "a".to_string(),
                    local_path: "/stale/a".to_string(),
                    remote_path: Some("plugins/a".to_string()),
                    ..Default::default()
                },
                homeboy_core::project::ProjectComponentAttachment {
                    id: "b".to_string(),
                    local_path: "/stale/b".to_string(),
                    remote_path: Some("plugins/b".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        for (id, local_path, remote_path) in [
            ("a", "/release/a", "plugins/a"),
            ("b", "/release/b", "plugins/b"),
        ] {
            let resolved = resolve_project_component(&project, id, None, Some(&projection))
                .expect("prepared source resolves");
            assert_eq!(resolved.local_path, local_path);
            assert_eq!(resolved.remote_path, remote_path);
        }
    }

    fn coupled_component(id: &str, path: &Path, deploy_together: &[&str]) -> Component {
        let mut component = component(id, path);
        component.deploy_together = deploy_together
            .iter()
            .map(|component_id| (*component_id).to_string())
            .collect();
        component
    }

    fn versioned_component(id: &str, path: &Path, version: &str) -> Component {
        std::fs::write(path.join("VERSION"), format!("{}\n", version)).expect("version file");
        let mut component = component(id, path);
        component.version_targets = Some(vec![VersionTarget {
            file: "VERSION".to_string(),
            pattern: Some(r"^(.+)$".to_string()),
            artifact_path: None,
        }]);
        component
    }

    fn calculate_component_status(
        component: &Component,
        remote_versions: &HashMap<String, String>,
    ) -> ComponentStatus {
        let mut git_probe_cache = GitProbeCache::default();
        calculate_component_status_with_git_cache(component, remote_versions, &mut git_probe_cache)
    }

    fn deploy_config() -> DeployConfig {
        DeployConfig {
            ..Default::default()
        }
    }

    fn project() -> Project {
        Project {
            id: "fixture".to_string(),
            ..Project::default()
        }
    }

    fn ssh_client() -> SshClient {
        SshClient {
            host: "localhost".to_string(),
            user: std::env::var("USER").unwrap_or_else(|_| "test".to_string()),
            port: 22,
            identity_file: None,
            auth: None,
            is_local: true,
            env: HashMap::new(),
        }
    }

    fn step<'a>(plan: &'a DeployComponentPlan, component_id: &str) -> &'a PlanStep {
        plan.plan
            .steps
            .iter()
            .find(|step| step.input_as::<String>("component_id").as_deref() == Some(component_id))
            .expect("component step")
    }

    #[test]
    fn plan_component_deploys_classifies_requested_components() {
        let temp = TempDir::new().expect("temp dir");
        let selected = component("selected", temp.path());
        let config = DeployConfig {
            component_ids: vec![
                "selected".to_string(),
                "missing".to_string(),
                "docs".to_string(),
            ],
            ..deploy_config()
        };

        let plan = plan_component_deploys(
            &config,
            std::slice::from_ref(&selected),
            &["docs".to_string()],
            &project(),
            "/var/www/example",
            &ssh_client(),
            &HashMap::new(),
        );

        assert_eq!(plan.plan.kind, PlanKind::Deploy);
        assert_eq!(step(&plan, "selected").status, PlanStepStatus::Ready);
        let missing = step(&plan, "missing");
        assert_eq!(missing.status, PlanStepStatus::Missing);
        assert_eq!(missing.missing, vec!["missing"]);
        let docs = step(&plan, "docs");
        assert_eq!(docs.status, PlanStepStatus::Disabled);
        assert_eq!(
            docs.skip_reason.as_deref(),
            Some("Non-deployable component (no artifact/deploy strategy)")
        );
        let ready: Vec<String> = plan
            .ready_components()
            .into_iter()
            .map(|component| component.id.clone())
            .collect();
        assert_eq!(ready, vec!["selected"]);

        let empty = plan_component_deploys(
            &deploy_config(),
            &[],
            &[],
            &project(),
            "/var/www/example",
            &ssh_client(),
            &HashMap::new(),
        );
        assert_eq!(empty.plan.steps[0].kind, "deploy_selection");
        assert_eq!(empty.plan.steps[0].status, PlanStepStatus::Missing);
        assert!(empty.ready_components().is_empty());
    }

    #[test]
    fn validate_deploy_plan_requires_complete_deploy_together_selection() {
        let temp = TempDir::new().expect("temp dir");
        let plugin = coupled_component("studio-plugin", temp.path(), &["studio-theme"]);
        let theme = component("studio-theme", temp.path());
        let plan_for = |ids: &[&str]| {
            let config = DeployConfig {
                component_ids: ids.iter().map(|id| id.to_string()).collect(),
                ..deploy_config()
            };
            let plan = plan_component_deploys(
                &config,
                &[plugin.clone(), theme.clone()],
                &[],
                &project(),
                "/var/www/example",
                &ssh_client(),
                &HashMap::new(),
            );
            (config, plan)
        };

        let (config, plan) = plan_for(&["studio-plugin"]);
        let err = validate_deploy_plan(&config, &plan).expect_err("partial group should fail");
        assert!(err
            .message
            .contains("Deploy selection omits coupled components"));
        assert!(err.details.to_string().contains("studio-theme"));

        let (config, plan) = plan_for(&["studio-plugin", "studio-theme"]);
        validate_deploy_plan(&config, &plan).expect("complete group should pass");
    }

    #[test]
    fn plan_outdated_steps_mark_outdated_components_ready_and_current_skipped() {
        let temp = TempDir::new().expect("temp dir");
        let outdated_path = temp.path().join("outdated");
        let current_path = temp.path().join("current");
        std::fs::create_dir(&outdated_path).expect("outdated dir");
        std::fs::create_dir(&current_path).expect("current dir");
        let outdated = versioned_component("outdated", &outdated_path, "1.0.0");
        let current = versioned_component("current", &current_path, "1.0.0");
        let remote_versions = HashMap::from([
            ("outdated".to_string(), "0.9.0".to_string()),
            ("current".to_string(), "1.0.0".to_string()),
        ]);

        let steps = plan_outdated_steps(&[outdated, current], &remote_versions, &HashMap::new());

        let outdated = steps
            .iter()
            .find(|step| step.input_as::<String>("component_id").as_deref() == Some("outdated"))
            .expect("outdated step");
        let current = steps
            .iter()
            .find(|step| step.input_as::<String>("component_id").as_deref() == Some("current"))
            .expect("current step");
        assert_eq!(outdated.status, PlanStepStatus::Ready);
        assert_eq!(current.status, PlanStepStatus::Skipped);
        assert_eq!(
            current.skip_reason.as_deref(),
            Some("Component is up to date")
        );
    }

    /// `--outdated` planning probes remote versions once and hands that pass
    /// to the orchestrator instead of leaving it to probe again.
    #[test]
    fn plan_components_returns_the_outdated_remote_version_probe() {
        let temp = TempDir::new().expect("temp dir");
        let local = temp.path().join("local");
        let remote = temp.path().join("remote");
        std::fs::create_dir_all(&local).expect("local dir");
        std::fs::create_dir_all(remote.join("plugin")).expect("remote dir");
        std::fs::write(remote.join("plugin/VERSION"), "0.9.0\n").expect("remote version");
        let mut outdated = versioned_component("outdated", &local, "1.0.0");
        outdated.remote_path = "plugin".to_string();
        let config = DeployConfig {
            outdated: true,
            ..deploy_config()
        };

        let planned = plan_components(
            &config,
            std::slice::from_ref(&outdated),
            &[],
            &project(),
            remote.to_str().expect("remote path"),
            &ssh_client(),
            &HashMap::new(),
        )
        .expect("outdated plan");

        assert_eq!(planned.components.len(), 1);
        assert_eq!(
            planned.remote_versions,
            Some(HashMap::from([(
                "outdated".to_string(),
                "0.9.0".to_string()
            )]))
        );

        let all = plan_components(
            &DeployConfig {
                all: true,
                ..deploy_config()
            },
            std::slice::from_ref(&outdated),
            &[],
            &project(),
            remote.to_str().expect("remote path"),
            &ssh_client(),
            &HashMap::new(),
        )
        .expect("all plan");
        assert_eq!(all.remote_versions, None);
    }

    #[cfg(unix)]
    fn write_fake_binary(path: &Path, script: &str) {
        homeboy_test_support::write_executable(path, script, 0o755).expect("write fake binary");
    }

    /// A checkout-less component's "local" version for `--outdated` planning
    /// comes from its GitHub repository's latest release tag rather than
    /// `version_targets` — there is no checkout to read those from (#14782).
    #[cfg(unix)]
    #[test]
    fn plan_outdated_steps_uses_the_latest_release_tag_for_a_checkout_less_component() {
        let _lock = homeboy_core::test_support::env_lock();
        let bin_dir = TempDir::new().expect("bin dir");
        write_fake_binary(
            &bin_dir.path().join("gh"),
            "#!/bin/sh\necho fake-test-token\nexit 0\n",
        );
        write_fake_binary(
            &bin_dir.path().join("curl"),
            "#!/bin/sh\ncat > /dev/null 2>&1\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  \
             *git/matching-refs/tags/*) printf '[]\\n200' ;;\n  \
             *releases/latest*) printf '%s' '{\"tag_name\":\"v1.5.0\"}'; printf '\\n200' ;;\n  \
             *) printf '\\n404' ;;\nesac\n",
        );
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut new_path = bin_dir.path().as_os_str().to_os_string();
        new_path.push(":");
        new_path.push(existing);
        let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", new_path);

        let checkout_less_component = |id: &str| Component {
            id: id.to_string(),
            local_path: format!("/tmp/homeboy-14782-outdated-{id}"),
            remote_url: Some(format!(
                "https://github.com/Extra-Chill-Test/outdated-fixture-{id}"
            )),
            ..Component::default()
        };

        for (id, remote_version, expected_status, expect_ready) in [
            ("behind", "1.6.0", ComponentStatus::BehindRemote, false),
            ("equal", "1.5.0", ComponentStatus::UpToDate, false),
            ("ahead", "1.4.0", ComponentStatus::NeedsUpdate, true),
        ] {
            let component = checkout_less_component(id);
            let remote_versions = HashMap::from([(id.to_string(), remote_version.to_string())]);

            let steps = plan_outdated_steps(
                std::slice::from_ref(&component),
                &remote_versions,
                &HashMap::new(),
            );
            let step = steps.first().expect("one step");

            assert_eq!(
                step.status,
                if expect_ready {
                    PlanStepStatus::Ready
                } else {
                    PlanStepStatus::Skipped
                },
                "id={id} remote={remote_version}"
            );
            assert_eq!(
                step.outputs.get("local_version").and_then(|v| v.as_str()),
                Some("1.5.0"),
                "id={id}: local version must come from the latest release tag"
            );
            assert_eq!(
                step.outputs.get("component_status"),
                Some(&serde_json::to_value(expected_status).expect("status serializes")),
                "id={id}"
            );
        }
    }

    #[test]
    fn plan_component_deploys_marks_behind_upstream_ready_and_current_skipped() {
        let temp = TempDir::new().expect("temp dir");
        let source = temp.path().join("source");
        let stale = temp.path().join("stale");
        let current = temp.path().join("current");
        std::fs::create_dir(&source).expect("source dir");

        init_source_repo(&source);
        clone_repo(&source, &stale);
        commit_upstream_change(&source);
        clone_repo(&source, &current);
        let stale = component("stale", &stale);
        let current = component("current", &current);
        let config = DeployConfig {
            behind_upstream: true,
            ..deploy_config()
        };

        let plan = plan_component_deploys(
            &config,
            &[stale, current],
            &[],
            &project(),
            "/var/www/example",
            &ssh_client(),
            &HashMap::new(),
        );

        assert_eq!(step(&plan, "stale").status, PlanStepStatus::Ready);
        assert_eq!(step(&plan, "current").status, PlanStepStatus::Skipped);
        assert_eq!(plan.ready_components().len(), 1);
        assert_eq!(plan.ready_components()[0].id, "stale");
    }

    /// Deployed-version drift wins over checkout state; when versions match,
    /// a checkout tracking a moved upstream is `BehindUpstream` and a detached
    /// or untracked checkout is `SourceStale`.
    #[test]
    fn component_status_combines_version_drift_with_checkout_freshness() {
        // (case, checkout args, upstream moves, local version, remote version, expected)
        let cases: [(&str, &[&str], bool, &str, &str, ComponentStatus); 6] = [
            (
                "tracking behind",
                &[],
                true,
                "1.0.0",
                "1.0.0",
                ComponentStatus::BehindUpstream,
            ),
            (
                "detached behind",
                &["checkout", "--detach", "HEAD"],
                true,
                "1.0.0",
                "1.0.0",
                ComponentStatus::SourceStale,
            ),
            (
                "detached at default",
                &["checkout", "--detach", "HEAD"],
                false,
                "1.0.0",
                "1.0.0",
                ComponentStatus::SourceStale,
            ),
            (
                "untracked branch behind",
                &["checkout", "-b", "configured-source"],
                true,
                "1.0.0",
                "1.0.0",
                ComponentStatus::SourceStale,
            ),
            (
                "tracking behind, remote drift",
                &[],
                true,
                "1.0.0",
                "2.0.0",
                ComponentStatus::BehindRemote,
            ),
            (
                "detached behind, remote newer",
                &["checkout", "--detach", "HEAD"],
                true,
                "0.12.2",
                "0.12.15",
                ComponentStatus::BehindRemote,
            ),
        ];

        for (name, checkout_args, upstream_moves, local_version, remote_version, expected) in cases
        {
            let temp = TempDir::new().expect("temp dir");
            let source = temp.path().join("source");
            let local = temp.path().join("local");
            std::fs::create_dir(&source).expect("source dir");
            init_source_repo(&source);
            clone_repo(&source, &local);
            if !checkout_args.is_empty() {
                run_git(&local, checkout_args);
            }
            if upstream_moves {
                commit_upstream_change(&source);
            }

            let stale = versioned_component("stale", &local, local_version);
            let remote_versions =
                HashMap::from([("stale".to_string(), remote_version.to_string())]);

            assert_eq!(
                calculate_component_status(&stale, &remote_versions),
                expected,
                "{name}"
            );
        }
    }

    /// Write a deployable component repo (homeboy.json + a deploy artifact) at
    /// `dir`, optionally declaring a non-active `lifecycle`.
    fn write_component_repo(dir: &Path, id: &str, lifecycle: Option<&str>) {
        let mut config = serde_json::json!({
            "id": id,
            "remote_path": format!("wp-content/plugins/{id}"),
            "build_artifact": "dist/plugin.zip",
        });
        if let Some(lifecycle) = lifecycle {
            config["lifecycle"] = serde_json::json!(lifecycle);
        }
        std::fs::write(dir.join("homeboy.json"), config.to_string()).expect("write homeboy.json");
        std::fs::create_dir_all(dir.join("dist")).expect("dist dir");
        std::fs::write(dir.join("dist/plugin.zip"), b"zip").expect("artifact");
    }

    #[test]
    fn load_project_components_skips_bundled_and_retired_lifecycle() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let workspace = home.path().join("workspace");
            let active_dir = workspace.join("active");
            let bundled_dir = workspace.join("bundled");
            let retired_dir = workspace.join("retired");
            std::fs::create_dir_all(&active_dir).expect("active dir");
            std::fs::create_dir_all(&bundled_dir).expect("bundled dir");
            std::fs::create_dir_all(&retired_dir).expect("retired dir");

            write_component_repo(&active_dir, "active", None);
            write_component_repo(&bundled_dir, "bundled", Some("bundled"));
            write_component_repo(&retired_dir, "retired", Some("retired"));

            let attach = |id: &str, dir: &Path| homeboy_core::project::ProjectComponentAttachment {
                id: id.to_string(),
                local_path: dir.to_string_lossy().to_string(),
                ..Default::default()
            };

            let project = Project {
                id: "site".to_string(),
                components: vec![
                    attach("active", &active_dir),
                    attach("bundled", &bundled_dir),
                    attach("retired", &retired_dir),
                ],
                ..Project::default()
            };

            let loaded = load_project_components_with_projection(&project, &[], false, None)
                .expect("load components succeeds");

            // Only the active component is a deploy obligation.
            let deployable_ids: Vec<&str> =
                loaded.deployable.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(deployable_ids, vec!["active"]);

            // Bundled/retired components are suppressed (not a hard error, not
            // deployable), matching the generic bundled dependency scenario.
            assert!(loaded.skipped.contains(&"bundled".to_string()));
            assert!(loaded.skipped.contains(&"retired".to_string()));
        });
    }

    /// #14795: a project-wide pass (`--outdated`/`--all`, empty
    /// `component_ids`) over a project whose attachments all have an empty
    /// `local_path` must resolve every component from its GitHub Release
    /// instead of hard-failing before resolution ever runs — the same
    /// checkout-less fallback #14793 already wired for a single named
    /// component, now reachable project-wide.
    #[cfg(unix)]
    #[test]
    fn load_project_components_resolves_project_wide_checkout_less_components() {
        // `with_isolated_home` already acquires `env_lock()` internally via
        // `HomeGuard::new()` (see its doc comment). Taking it again here on
        // the same thread self-deadlocks on the non-reentrant mutex — this
        // test hung indefinitely until fixed (#14813).
        homeboy_core::test_support::with_isolated_home(|home| {
            let components_dir = home
                .path()
                .join(".config")
                .join("homeboy")
                .join("components");
            std::fs::create_dir_all(&components_dir).expect("components dir");
            for id in ["chubes-gallery-lightbox", "data-machine"] {
                std::fs::write(
                    components_dir.join(format!("{id}.json")),
                    serde_json::json!({
                        "remote_url": format!("https://github.com/Extra-Chill/{id}.git")
                    })
                    .to_string(),
                )
                .expect("write standalone component config");
            }

            let bin_dir = home.path().join("fake-bin");
            std::fs::create_dir_all(&bin_dir).expect("bin dir");
            write_fake_binary(
                &bin_dir.join("gh"),
                "#!/bin/sh\necho fake-test-token\nexit 0\n",
            );
            write_fake_binary(
                &bin_dir.join("curl"),
                "#!/bin/sh\n\
                 cat > /dev/null 2>&1\n\
                 for arg in \"$@\"; do last=\"$arg\"; done\n\
                 case \"$last\" in\n\
                 \x20\x20*git/matching-refs/tags/*) printf '[]\\n200' ;;\n\
                 \x20\x20*releases/latest*) printf '%s' '{\"tag_name\":\"v1.0.0\"}'; printf '\\n200' ;;\n\
                 \x20\x20*homeboy.json*) printf '%s' '{\"id\":\"fixture\",\"remote_path\":\"wp-content/plugins/fixture\",\"build_artifact\":\"dist/fixture.zip\"}'; printf '\\n200' ;;\n\
                 \x20\x20*) printf '\\n404' ;;\n\
                 esac\n",
            );
            let existing = std::env::var_os("PATH").unwrap_or_default();
            let mut new_path = bin_dir.as_os_str().to_os_string();
            new_path.push(":");
            new_path.push(existing);
            let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", new_path);

            let attach = |id: &str| homeboy_core::project::ProjectComponentAttachment {
                id: id.to_string(),
                local_path: String::new(),
                ..Default::default()
            };

            let project = Project {
                id: "site".to_string(),
                components: vec![attach("chubes-gallery-lightbox"), attach("data-machine")],
                ..Project::default()
            };

            // The project-wide deploy preflight gate must not hard-fail on the
            // empty local_path before resolution ever runs.
            project::validate_deploy_component_local_paths(&project, &[])
                .expect("project-wide --outdated/--all preflight must not hard-fail");

            // Resolution itself must actually materialize both components from
            // their GitHub Release, exactly as `--outdated`/`--all` planning
            // does for a project with no local checkouts at all.
            let loaded = load_project_components_with_projection(&project, &[], false, None)
                .expect("project-wide load must resolve every checkout-less component");

            let deployable_ids: Vec<&str> =
                loaded.deployable.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(
                deployable_ids,
                vec!["chubes-gallery-lightbox", "data-machine"]
            );
            for component in &loaded.deployable {
                assert_eq!(component.remote_path, "wp-content/plugins/fixture");
            }
        });
    }
}
