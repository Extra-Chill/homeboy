//! Linked component worktrees of a multi-component Cook (#20274).
//!
//! The first `--repo` is the primary component, provisioned by the normal
//! Cook destination path. Each further `--repo` gets one Homeboy-managed
//! worktree on the Cook's branch, created here before dispatch.

use super::run::*;
use homeboy::agents::agent_task_linked_components::{
    validate_workspace_placeholders, AgentTaskLinkedComponent, AgentTaskLinkedComponents,
};

/// Refuse gate placeholders this Cook cannot bind, before anything is
/// provisioned. `primary` is the resolved primary component id; linked names
/// are the resolved `--repo` selectors.
pub(crate) fn validate_cook_workspace_placeholders(
    args: &AgentTaskCookArgs,
    primary: Option<&str>,
) -> homeboy::core::Result<()> {
    let linked = args
        .dispatch
        .repo
        .linked()
        .iter()
        .map(|selector| super::run_repository::resolve_cook_repo_selector(selector))
        .collect::<homeboy::core::Result<Vec<_>>>()?;
    let primary = primary
        .map(str::to_string)
        .or_else(|| primary_component(args));
    let declared = primary
        .iter()
        .map(String::as_str)
        .chain(linked.iter().map(String::as_str))
        .collect::<Vec<_>>();
    validate_workspace_placeholders(
        args.gates.verify.iter().chain(&args.gates.private_verify),
        &declared,
    )
}

fn primary_component(args: &AgentTaskCookArgs) -> Option<String> {
    args.component
        .clone()
        .or_else(|| args.dispatch.repo.primary().map(str::to_string))
}

/// Provision one managed worktree per linked component on the Cook branch.
/// `primary` is the resolved primary component id; `primary_path` is the resolved primary destination, whose branch names the
/// linked branches when `--head` is absent.
pub(crate) fn provision_linked_components(
    args: &AgentTaskCookArgs,
    primary: Option<&str>,
    primary_path: Option<&Path>,
) -> homeboy::core::Result<Option<AgentTaskLinkedComponents>> {
    if args.dispatch.repo.linked().is_empty() {
        return Ok(None);
    }
    let primary = primary
        .map(str::to_string)
        .or_else(|| primary_component(args))
        .ok_or_else(|| {
            homeboy::core::Error::validation_missing_argument(vec![
                "a multi-component Cook needs a primary --repo".to_string(),
            ])
        })?;
    let branch = args
        .head
        .clone()
        .or_else(|| primary_path.and_then(checkout_branch))
        .ok_or_else(|| {
            homeboy::core::Error::validation_missing_argument(vec![
                "--head <branch> is required for a multi-component Cook whose primary destination has no branch".to_string(),
            ])
        })?;
    let mut seen = vec![primary.clone()];
    let mut linked = Vec::new();
    for selector in args.dispatch.repo.linked() {
        let selector = super::run_repository::resolve_cook_repo_selector(selector)?;
        let target =
            homeboy::core::component::resolve_target(homeboy::core::component::TargetSpec {
                component_id: Some(&selector),
                ..Default::default()
            })?;
        if seen.contains(&target.component_id) {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "repo",
                format!(
                    "--repo `{}` is declared more than once in this Cook",
                    target.component_id
                ),
                Some(selector),
                None,
            ));
        }
        seen.push(target.component_id.clone());
        let source = target
            .git_root
            .clone()
            .unwrap_or(target.source_path.clone());
        let from = homeboy_core::git::default_remote_branch(&source);
        let base = homeboy_core::git::default_branch_name(&source).unwrap_or_else(|| "main".into());
        let created =
            homeboy::core::worktree::create(homeboy::core::worktree::WorktreeCreateOptions {
                component_id: target.component_id.clone(),
                branch: branch.clone(),
                from: from.clone(),
                task_url: args.dispatch.task_url.clone(),
                run_id: None,
                cleanup_policy: None,
                require_handoff_freshness: false,
                source_path: Some(source.display().to_string()),
            })?;
        let path = PathBuf::from(&created.record.worktree_path);
        // The fork point with the base, so a reused worktree that already
        // carries this Cook's commits still publishes them.
        let base_sha = from
            .as_deref()
            .and_then(|from| {
                homeboy_core::git::run_git_trimmed(&path, &["merge-base", "HEAD", from]).ok()
            })
            .or_else(|| homeboy_core::git::rev_parse(&path, "HEAD"))
            .ok_or_else(|| {
                homeboy::core::Error::internal_unexpected(format!(
                    "linked worktree {} has no HEAD commit",
                    path.display()
                ))
            })?;
        linked.push(AgentTaskLinkedComponent {
            component: target.component_id,
            handle: created.record.id,
            path: path.display().to_string(),
            branch: branch.clone(),
            base,
            base_sha,
        });
    }
    Ok(Some(AgentTaskLinkedComponents::new(primary, linked)))
}

fn checkout_branch(path: &Path) -> Option<String> {
    homeboy_core::git::run_git_trimmed(path, &["symbolic-ref", "--short", "HEAD"])
        .ok()
        .filter(|branch| !branch.is_empty())
}
