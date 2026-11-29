use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::project::{remote_path_conflicts, Project, RemotePathConflict};

use super::types::{ComponentDeployResult, DeployConfig, DeployOrchestrationResult};
use super::DeployTarget;

#[cfg(test)]
mod tests;

pub(super) fn resolve_selection(project: &Project, config: &DeployConfig) -> Result<DeployConfig> {
    project.validate_remote_path_aliases()?;
    let mut selection = config.clone();
    selection.component_ids.clear();
    for id in &config.component_ids {
        let owner = project.remote_path_owner(id);
        if owner != id {
            if !config.check || config.target == Some(DeployTarget::Provider) {
                return Err(Error::validation_invalid_argument(
                    "componentIds",
                    format!("Component '{id}' is a read-only remote path alias; select canonical owner '{owner}' instead"),
                    Some(id.clone()),
                    None,
                ));
            }
            homeboy_core::log_status!(
                "deploy",
                "Checking canonical owner '{}' for alias '{}'",
                owner,
                id
            );
        }
        if !selection.component_ids.iter().any(|id| id == owner) {
            selection.component_ids.push(owner.to_string());
        }
    }
    Ok(selection)
}

pub(super) fn validate_selection(
    project: &Project,
    base_path: &str,
    config: &mut DeployConfig,
    loaded: &mut super::planning::LoadedComponents,
) -> Result<Vec<RemotePathConflict>> {
    let conflicts = conflicts(project, base_path, config, &loaded.path_claimants);
    if !config.check {
        refuse_conflicts(project, &conflicts)?;
        return Ok(conflicts);
    }
    let conflicted: std::collections::HashSet<_> = conflicts
        .iter()
        .flat_map(|conflict| conflict.components.iter().map(|claim| claim.id.as_str()))
        .collect();
    loaded
        .deployable
        .retain(|component| !conflicted.contains(component.id.as_str()));
    loaded
        .extension_skipped
        .retain(|skip| !conflicted.contains(skip.id.as_str()));
    config
        .component_ids
        .retain(|id| !conflicted.contains(id.as_str()));
    Ok(conflicts)
}

/// A selected ref can supply different portable config from the checkout we
/// first validated. Compare the new destinations with each other and with the
/// other claims in the project before building a payload.
pub(super) fn validate_materialized_paths(
    project: &Project,
    base_path: &str,
    config: &DeployConfig,
    original: &[Component],
    materialized: &[Component],
) -> Result<()> {
    let claims = original
        .iter()
        .filter(|original| !materialized.iter().any(|new| new.id == original.id))
        .chain(materialized);
    refuse_conflicts(project, &conflicts(project, base_path, config, claims))
}

fn conflicts<'a>(
    project: &Project,
    base_path: &str,
    config: &DeployConfig,
    claimants: impl IntoIterator<Item = &'a Component>,
) -> Vec<RemotePathConflict> {
    // Selected components reaching this point actually take the server route.
    // Unselected provider-only peers do not claim an installation directory.
    remote_path_conflicts(
        project,
        base_path,
        claimants.into_iter().filter(|component| {
            config.component_ids.is_empty()
                || config.component_ids.contains(&component.id)
                || super::route::resolve(project, &component.id, config) == DeployTarget::Server
        }),
    )
    .into_iter()
    .filter(|conflict| {
        config.component_ids.is_empty()
            || conflict
                .components
                .iter()
                .any(|claim| config.component_ids.contains(&claim.id))
    })
    .collect()
}

fn refuse_conflicts(project: &Project, conflicts: &[RemotePathConflict]) -> Result<()> {
    if conflicts.is_empty() {
        return Ok(());
    }
    let messages = conflicts
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let mut error = Error::validation_invalid_argument(
        "components.remote_path",
        format!(
            "Ambiguous project remote path ownership: {}",
            messages.join("; ")
        ),
        Some(project.id.clone()),
        None,
    );
    error.details["remote_path_conflicts"] = serde_json::json!(conflicts);
    Err(error.with_hint("Use distinct remote paths or declare read-only remote_path_aliases pointing to the canonical owner"))
}

pub(super) fn append_conflicts(
    result: &mut DeployOrchestrationResult,
    conflicts: Vec<RemotePathConflict>,
) {
    for conflict in conflicts {
        let mut row = ComponentDeployResult::new(&Component::default(), "");
        row.id = conflict.components[0].id.clone();
        row.status = "failed".to_string();
        row.local_path = None;
        row.remote_path = Some(conflict.remote_path.clone());
        row.error_code = Some("deploy.remote_path_collision".to_string());
        row.error = Some(conflict.to_string());
        row.remote_path_conflict = Some(conflict);
        result.results.push(row);
        result.summary.total += 1;
        result.summary.failed += 1;
    }
}
