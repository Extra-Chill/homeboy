//! Preview and apply share one frozen, dependency-aware release schedule.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use homeboy_core::component::{self, Component};
use homeboy_core::error::{Error, Result};
use homeboy_core::{extension, git, plan::PlanStepStatus};
use homeboy_engine_primitives::{content_hash::sha256_hex, shell::shell_arg};
use serde::Serialize;
use serde_json::json;

use super::cascade_graph::{self, CascadeEdge};
use super::scope::ReleaseScope;
use super::types::ReleaseCommandInput;
use super::workflow::{
    command_bump, command_options, extract_new_version_from_plan, skipped_reason_from_plan,
};

const UPDATE_ACTION: &str = "release.update_dependency";
const PATCH: &str = "patch";

#[derive(Debug, Serialize)]
pub struct CascadePlan {
    pub id: String,
    pub applicable: bool,
    nodes: Vec<CascadeNode>,
}

#[derive(Debug, Default, Serialize)]
struct CascadeNode {
    component: String,
    repository: Option<String>,
    path: Option<String>,
    source_revision: Option<String>,
    current_version: Option<String>,
    proposed_version: Option<String>,
    tag: Option<String>,
    required_gates: Vec<String>,
    status: NodeStatus,
    reason: Option<String>,
    dependency_updates: Vec<PinUpdate>,
    update_extension: Option<String>,
    preview_command: Option<String>,
    release_command: Option<String>,
    #[serde(skip)]
    fingerprint: String,
    #[serde(skip)]
    remote_refs: String,
    #[serde(skip)]
    configuration: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum NodeStatus {
    Ready,
    AlreadySatisfied,
    Unregistered,
    Ambiguous,
    RequiresAuthorization,
    #[default]
    Blocked,
}

#[derive(Debug, Serialize)]
struct PinUpdate {
    #[serde(flatten)]
    edge: CascadeEdge,
    proposed_version: Option<String>,
    proposed_tag: Option<String>,
    already_satisfied: bool,
    upstream_unchanged: bool,
}

impl PinUpdate {
    fn requires_update(&self) -> bool {
        !self.already_satisfied && !self.upstream_unchanged
    }
}

#[derive(Debug, Serialize)]
pub struct CascadeResult {
    pub plan_id: String,
    released: Vec<ReleasedCoordinates>,
}

#[derive(Debug, Serialize)]
struct ReleasedCoordinates {
    component_id: String,
    version: String,
    tag: String,
    sha: String,
}

pub fn plan_cascade(input: &ReleaseCommandInput) -> Result<CascadePlan> {
    if input.recover
        || input.retag
        || input.pipeline.head
        || input.pipeline.deploy
        || input.pipeline.protected_branch
        || input.pipeline.protected_branch_resume
        || input.pipeline.from_artifacts.is_some()
        || input.readiness.is_some()
    {
        return Err(cascade_error(
            "Cascade only supports ordinary releases with local preflight",
        ));
    }
    let root = component::resolve_effective(
        Some(&input.component_id),
        input.path_override.as_deref(),
        None,
    )?;
    let graph = cascade_graph::discover(root)?;
    let mut nodes: Vec<CascadeNode> = Vec::new();
    let mut repositories = BTreeSet::new();
    for (id, edges) in graph.nodes {
        let updates = edges
            .into_iter()
            .map(|edge| {
                let upstream = nodes
                    .iter()
                    .find(|node| node.component == edge.declaration.upstream);
                let proposed_version = upstream.and_then(|node| node.proposed_version.clone());
                let proposed_tag = upstream.and_then(|node| node.tag.clone());
                let already_satisfied = proposed_version.as_deref().is_some_and(|version| {
                    !edge.pins.is_empty()
                        && edge.pins.iter().all(|pin| {
                            // A revision-bound pin cannot be verified until the release commit exists.
                            pin.package.locked_reference.is_none()
                                && pin.package.constraint.as_deref().and_then(parse_version)
                                    == parse_version(version)
                                && pin
                                    .package
                                    .locked_version
                                    .as_deref()
                                    .and_then(parse_version)
                                    == parse_version(version)
                        })
                });
                PinUpdate {
                    edge,
                    proposed_version,
                    proposed_tag,
                    already_satisfied,
                    upstream_unchanged: upstream
                        .is_some_and(|node| node.status == NodeStatus::AlreadySatisfied),
                }
            })
            .collect();
        let mut node = CascadeNode {
            component: id.clone(),
            dependency_updates: updates,
            ..Default::default()
        };
        if let Some(component) = graph.components.get(&id) {
            let mut release_input = input.clone();
            release_input.component_id = id;
            release_input.path_override = Some(component.local_path.clone());
            release_input.dry_run = true;
            if !node.dependency_updates.is_empty() {
                release_input.bump_override = Some(PATCH.to_string());
            }
            if let Err(error) = plan_node(&mut node, component, &release_input) {
                node.reason = Some(error.to_string());
            }
            if node.status == NodeStatus::Ready && !repositories.insert(node.repository.clone()) {
                node.status = NodeStatus::RequiresAuthorization;
                node.reason = Some(
                    "An earlier node releases this repository; replan this node after that release"
                        .into(),
                );
            }
        } else {
            node.status = NodeStatus::Unregistered;
            node.reason = Some("Register the downstream component and rerun the preview".into());
        }
        nodes.push(node);
    }
    let applicable = nodes
        .first()
        .is_some_and(|node| node.status == NodeStatus::Ready)
        && nodes.iter().all(|node| {
            matches!(
                node.status,
                NodeStatus::Ready | NodeStatus::AlreadySatisfied
            )
        });
    let fingerprints: Vec<_> = nodes.iter().map(|node| &node.fingerprint).collect();
    let identity = encode(&json!({
        "schema": "homeboy/cascade-plan/v1",
        "nodes": nodes,
        "inputs": fingerprints,
    }))?;
    Ok(CascadePlan {
        id: format!("sha256:{}", sha256_hex(&identity)),
        applicable,
        nodes,
    })
}

fn plan_node(
    node: &mut CascadeNode,
    component: &Component,
    input: &ReleaseCommandInput,
) -> Result<()> {
    let path = Path::new(&component.local_path);
    node.path = Some(component.local_path.clone());
    node.repository = git::remote_url(path, &git::resolve_default_remote(path))
        .map(|url| git::redact_push_url(&url))
        .or_else(|| git::toplevel(path));
    node.preview_command = Some(release_command(input, input.bump_override.as_deref(), true));
    node.current_version = super::version::read_component_version(component)
        .ok()
        .map(|version| version.version);
    node.source_revision = git::head_sha(path);
    let scope = ReleaseScope::resolve(component, &input.component_id)?.with_local_history();
    if git::output_optional(path, &["rev-parse", "--is-shallow-repository"]).as_deref()
        != Some("false")
        || git::output_optional(
            path,
            &[
                "config",
                "--get-regexp",
                "^(extensions\\.partialclone|remote\\..*\\.promisor)$",
            ],
        )
        .is_some()
    {
        return Err(cascade_error(
            "Cascade needs complete local Git history; sync this checkout before previewing",
        ));
    }
    let (bump, _) = command_bump(input, component, &scope)?;
    let mut options = command_options(input, bump);
    options.cascade_preview = true;
    options.pending_cascade_pin = node
        .dependency_updates
        .iter()
        .any(PinUpdate::requires_update);
    if let Some(owner) = super::ci_owned_release_result(input)? {
        node.status = NodeStatus::RequiresAuthorization;
        node.reason = owner.release_summary.first().cloned();
        return Ok(());
    }
    if component.release.refresh_dependencies {
        node.status = NodeStatus::RequiresAuthorization;
        node.reason = Some("Release-time dependency refresh needs a separate release".into());
        return Ok(());
    }
    let plan = super::plan(&input.component_id, &options)?;
    node.proposed_version = extract_new_version_from_plan(&plan);
    node.tag = node
        .proposed_version
        .as_deref()
        .map(|version| scope.tag_name(version));
    node.required_gates = plan
        .plan
        .steps
        .iter()
        .filter(|step| step.status == PlanStepStatus::Ready && step.id.starts_with("preflight."))
        .map(|step| step.id.clone())
        .collect();
    if let Some(reason) = skipped_reason_from_plan(&plan) {
        node.status = match reason.as_str() {
            "release-already-at-head" => NodeStatus::AlreadySatisfied,
            "major-requires-flag" => NodeStatus::RequiresAuthorization,
            _ => NodeStatus::Blocked,
        };
        node.reason = Some(reason);
        return Ok(());
    }
    let version = node
        .proposed_version
        .as_deref()
        .ok_or_else(|| cascade_error("No version was planned"))?;
    node.release_command = Some(release_command(input, Some(version), false));
    if plan
        .semver_recommendation()
        .is_some_and(|rec| rec.is_underbump)
        && !input.force_lower_bump
    {
        node.status = NodeStatus::RequiresAuthorization;
        node.reason = Some("Requested bump is below the release recommendation".into());
        return Ok(());
    }
    if !super::workspace::in_place_eligible(component, false, false) {
        return Err(cascade_error("Cascade needs a clean checkout on the default branch; use a separate release for staging or protected-branch workflows"));
    }
    let mut authorities = BTreeSet::new();
    for ext in super::context::resolve_extensions(component)? {
        if ext.provides_action(UPDATE_ACTION) {
            authorities.insert(ext.id);
        }
    }
    if node
        .dependency_updates
        .iter()
        .any(|pin| pin.edge.conflicting_declarations || pin.edge.upstream_candidates.len() > 1)
        || (options.pending_cascade_pin && authorities.len() > 1)
    {
        node.status = NodeStatus::Ambiguous;
        node.reason = Some(
            "Resolve competing dependency declarations, package owners or update extensions".into(),
        );
        return Ok(());
    }
    for pin in node
        .dependency_updates
        .iter()
        .filter(|pin| pin.requires_update())
    {
        validate_pin(pin)?;
    }
    if !node.dependency_updates.is_empty() && !options.pending_cascade_pin {
        node.status = NodeStatus::AlreadySatisfied;
        node.reason = Some("All incoming pins already match the proposed releases".into());
        node.proposed_version = None;
        node.tag = None;
        node.release_command = None;
        return Ok(());
    }
    if options.pending_cascade_pin {
        node.update_extension = Some(authorities.into_iter().next().ok_or_else(|| cascade_error("No extension provides release.update_dependency; update the pin separately before releasing"))?);
    }
    node.remote_refs = remote_snapshot(component, &scope, node.tag.as_deref())?;
    // HomeboyPlan includes volatile metadata. Bind only the executable steps and policy.
    node.configuration = configuration_identity(component)?;
    node.fingerprint = sha256_hex(&encode(&json!({
        "configuration": node.configuration, "steps": plan.plan.steps,
        "policy": plan.plan.policy, "remote_refs": node.remote_refs,
    }))?);
    node.status = NodeStatus::Ready;
    Ok(())
}

fn configuration_identity(component: &Component) -> Result<String> {
    let path = Path::new(&component.local_path);
    let remote = git::resolve_default_remote(path);
    // Include the actual push destination, not just the fetch URL displayed in the preview.
    let push_url = git::run_git(
        path,
        &["remote", "get-url", "--push", &remote],
        "resolve cascade push destination",
    )?;
    Ok(sha256_hex(&encode(&json!({
        "component": component,
        "extensions": super::context::extension_manifest_provenance(component)?,
        "push_url": push_url,
    }))?))
}

fn validate_pin(pin: &PinUpdate) -> Result<()> {
    let edge = &pin.edge.declaration;
    let Some(version) = pin.proposed_version.as_deref().and_then(parse_version) else {
        return Err(cascade_error(format!(
            "Upstream '{}' has no proposed release for {}",
            edge.upstream, edge.package
        )));
    };
    if edge
        .policy
        .as_ref()
        .is_some_and(|policy| policy.breaking.is_some())
        || edge.lock.is_some()
        || edge.source.is_some()
        || edge.update.is_some()
        || edge.rebuild
        || !edge.post_update.is_empty()
        || !edge.test.is_empty()
    {
        return Err(cascade_error(format!(
            "{} has stack-specific pin or update policy; run the dependency update separately",
            edge.package
        )));
    }
    if pin.edge.pins.is_empty() || pin.edge.pins.iter().any(|pin| pin.manifest.is_none()) {
        return Err(cascade_error(format!(
            "No declared pin location found for {}; update it separately",
            edge.package
        )));
    }
    let locked = pin.edge.pins.iter().find_map(|pin| {
        pin.package
            .locked_version
            .as_deref()
            .and_then(parse_version)
    });
    if locked.as_ref().is_some_and(|locked| *locked > version) {
        return Err(cascade_error(format!(
            "{} would be downgraded from {} to {version}",
            edge.package,
            locked.unwrap()
        )));
    }
    if edge
        .policy
        .as_ref()
        .is_some_and(|policy| policy.max.is_some())
        && !locked.is_some_and(|locked| locked.major == version.major)
    {
        return Err(cascade_error(format!(
            "{} cannot establish a same-major update",
            edge.package
        )));
    }
    Ok(())
}

fn remote_snapshot(
    component: &Component,
    scope: &ReleaseScope,
    proposed_tag: Option<&str>,
) -> Result<String> {
    let path = Path::new(&component.local_path);
    let remote = git::resolve_default_remote(path);
    let branch = format!(
        "refs/heads/{}",
        super::planning_git::default_branch(component)
    );
    let pattern = scope.tag_prefix().map_or_else(
        || "refs/tags/v*".to_string(),
        |prefix| format!("refs/tags/{prefix}-v*"),
    );
    let refs = git::run_git_with_env_timeout(
        path,
        &["ls-remote", "--refs", "--", &remote, &branch, &pattern],
        "inspect cascade release refs",
        &[],
        Duration::from_secs(30),
    )?;
    let mut lines: Vec<_> = refs.lines().collect();
    lines.sort_unstable();
    let mut has_branch = false;
    for (sha, reference) in lines.iter().filter_map(|line| line.split_once('\t')) {
        if reference == branch {
            has_branch = true;
            if !git::is_ancestor(&scope.git_root, sha, "HEAD")? {
                return Err(cascade_error("Remote release branch is not contained in HEAD; sync the checkout and preview again"));
            }
        } else {
            if proposed_tag.is_some_and(|tag| reference.strip_prefix("refs/tags/") == Some(tag)) {
                return Err(cascade_error(format!(
                    "Proposed release tag already exists: {reference}"
                )));
            }
            if git::output_optional(path, &["rev-parse", "--verify", reference]).as_deref()
                != Some(sha)
            {
                return Err(cascade_error(format!("Local release tag differs from remote: {reference}; sync tags and preview again")));
            }
        }
    }
    if !has_branch {
        return Err(cascade_error("Remote default branch is missing"));
    }
    if proposed_tag.is_some_and(|tag| git::tag_exists_locally(&scope.git_root, tag).unwrap_or(true))
    {
        return Err(cascade_error("Proposed release tag already exists locally"));
    }
    Ok(lines.join("\n"))
}

/// Verify the reviewed identity before any mutation, then execute exactly its nodes.
pub fn apply_cascade(input: &ReleaseCommandInput, expected_id: &str) -> Result<CascadeResult> {
    if input.dry_run {
        return Err(cascade_error("A preview cannot apply a cascade plan"));
    }
    let plan = plan_cascade(input)?;
    if plan.id != expected_id {
        return Err(cascade_error(
            "Cascade plan identity changed; review a fresh --cascade --dry-run preview",
        ));
    }
    if !plan.applicable {
        return Err(cascade_error(
            "Cascade plan is not applicable; inspect its node statuses and commands",
        ));
    }
    let mut released = BTreeMap::new();
    let mut order = Vec::new();
    for node in plan
        .nodes
        .iter()
        .filter(|node| node.status == NodeStatus::Ready)
    {
        let coordinates = apply_node(input, node, &released)?;
        order.push(coordinates.component_id.clone());
        released.insert(coordinates.component_id.clone(), coordinates);
    }
    Ok(CascadeResult {
        plan_id: plan.id,
        released: order
            .into_iter()
            .filter_map(|id| released.remove(&id))
            .collect(),
    })
}

fn apply_node(
    input: &ReleaseCommandInput,
    node: &CascadeNode,
    released: &BTreeMap<String, ReleasedCoordinates>,
) -> Result<ReleasedCoordinates> {
    let path = node
        .path
        .as_deref()
        .ok_or_else(|| cascade_error("Missing checkout"))?;
    let version = node
        .proposed_version
        .as_deref()
        .ok_or_else(|| cascade_error("Missing proposed version"))?;
    let tag = node
        .tag
        .as_deref()
        .ok_or_else(|| cascade_error("Missing proposed tag"))?;
    let component = component::resolve_effective(Some(&node.component), Some(path), None)?;
    let scope = ReleaseScope::resolve(&component, &node.component)?;
    if git::head_sha(Path::new(path)) != node.source_revision
        || !super::workspace::in_place_eligible(&component, false, false)
        || configuration_identity(&component)? != node.configuration
        || remote_snapshot(&component, &scope, Some(tag))? != node.remote_refs
    {
        return Err(cascade_error(format!(
            "Source or refs changed for {}; stop and replan",
            node.component
        )));
    }
    if let Some(extension_id) = &node.update_extension {
        for pin in node
            .dependency_updates
            .iter()
            .filter(|pin| pin.requires_update())
        {
            let upstream = released
                .get(&pin.edge.declaration.upstream)
                .ok_or_else(|| cascade_error("Required upstream release did not complete"))?;
            let result = extension::invoke::action_api::invoke_action(
                extension_id,
                UPDATE_ACTION,
                None,
                &[],
                Some(&json!({
                    "release": {"component_id": node.component, "local_path": path, "version": upstream.version, "tag": upstream.tag},
                    "dependency": {"released_id": upstream.component_id, "package": pin.edge.declaration.package, "version": upstream.version, "tag": upstream.tag, "sha": upstream.sha},
                })),
            )?;
            if result.get("success").and_then(serde_json::Value::as_bool) == Some(false) {
                return Err(cascade_error(format!(
                    "Dependency update failed for {}",
                    node.component
                )));
            }
        }
        let changes = git::get_uncommitted_changes(path)?;
        let allowed: BTreeSet<_> = node
            .dependency_updates
            .iter()
            .filter(|pin| pin.requires_update())
            .flat_map(|pin| &pin.edge.pins)
            .flat_map(|pin| [pin.manifest.as_ref(), pin.lockfile.as_ref()])
            .flatten()
            .collect();
        let files: BTreeSet<_> = changes
            .staged
            .iter()
            .chain(&changes.unstaged)
            .chain(&changes.untracked)
            .collect();
        if git::head_sha(Path::new(path)) != node.source_revision
            || files.iter().any(|file| {
                let changed = Path::new(&scope.git_root).join(file);
                !allowed.iter().any(|pin_path| **pin_path == changed)
            })
        {
            return Err(cascade_error(format!("Dependency updater changed source or files outside the reviewed pin locations for {}", node.component)));
        }
        if changes.has_changes {
            if let Some(identity) = &input.git_identity {
                git::configure_identity(path, &git::parse_git_identity(Some(identity)))?;
            }
            let mut args = vec!["--literal-pathspecs", "add", "--"];
            args.extend(files.into_iter().map(String::as_str));
            git::run_git(
                Path::new(&scope.git_root),
                &args,
                "stage reviewed dependency pin updates",
            )?;
            git::run_git(
                Path::new(path),
                &["commit", "-m", "chore: update cascade dependency pins"],
                "commit reviewed dependency pin updates",
            )?;
        } else {
            return Err(cascade_error(format!(
                "Expected dependency changes for {}; none were made",
                node.component
            )));
        }
    }
    let mut input = input.clone();
    input.component_id = node.component.clone();
    input.path_override = Some(path.to_string());
    input.bump_override = Some(version.to_string());
    let source = git::get_head_commit(path)?;
    let (result, exit) = super::workflow::run_cascade_release(input, source, version.to_string())?;
    if exit != 0
        || result.status != "released"
        || result.tag.as_deref() != Some(tag)
        || result.new_version.as_deref() != Some(version)
    {
        return Err(cascade_error(format!("{} did not complete the reviewed release; inspect its checkout and tags before retrying", node.component)));
    }
    Ok(ReleasedCoordinates {
        component_id: node.component.clone(),
        version: version.to_string(),
        tag: tag.to_string(),
        sha: git::get_tag_commit(path, tag)?,
    })
}

fn parse_version(value: &str) -> Option<semver::Version> {
    semver::Version::parse(value.trim_start_matches(['v', 'V'])).ok()
}

fn cascade_error(message: impl Into<String>) -> Error {
    Error::invalid_argument("cascade", message)
}

fn encode(value: &serde_json::Value) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|error| Error::internal_json(error.to_string(), Some("cascade plan".into())))
}

fn release_command(input: &ReleaseCommandInput, version: Option<&str>, preview: bool) -> String {
    let mut cmd = format!(
        "homeboy release {} --path {}",
        shell_arg(&input.component_id),
        shell_arg(input.path_override.as_deref().unwrap_or("."))
    );
    if let Some(version) = version {
        cmd.push_str(&format!(" --bump {}", shell_arg(version)));
    }
    cmd.push_str(if preview { " --dry-run" } else { " --apply" });
    if input.skip_checks {
        cmd.push_str(" --skip-checks");
    }
    for gate in &input.skip_checks_granular {
        cmd.push_str(&format!(" --skip-checks={}", shell_arg(gate)));
    }
    if input.skip_build_validation {
        cmd.push_str(" --skip-build-validation");
    }
    if input.skip_deps_hydration {
        cmd.push_str(" --skip-deps-hydration");
    }
    if input.pipeline.skip_publish {
        cmd.push_str(" --skip-publish");
    }
    if input.skip_github_release {
        cmd.push_str(" --no-github-release --i-know-this-is-a-manual-tag-only-release");
    }
    if input.force_lower_bump {
        cmd.push_str(" --force-lower-bump");
    }
    if let Some(identity) = &input.git_identity {
        cmd.push_str(&format!(" --git-identity {}", shell_arg(identity)));
    }
    cmd
}
