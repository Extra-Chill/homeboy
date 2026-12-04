use crate::component::Component;
use crate::error::Result;
use crate::project;

fn update_project_references(old_id: &str, new_id: &str) -> Result<()> {
    let projects = project::list()?;
    for proj in projects {
        if project::has_component(&proj, old_id) {
            let updated_components: Vec<project::ProjectComponentAttachment> = proj
                .components
                .into_iter()
                .map(|mut component| {
                    if component.id == old_id {
                        component.id = new_id.to_string();
                    }
                    component
                })
                .collect();
            project::set_component_attachments(&proj.id, updated_components)?;
        }
    }
    Ok(())
}

/// Find project associations using the canonical project attachment model.
pub fn associated_projects(component_id: &str) -> Result<Vec<String>> {
    let projects = project::list().unwrap_or_default();
    Ok(projects
        .into_iter()
        .filter(|project| project::has_component(project, component_id))
        .map(|project| project.id)
        .collect())
}

pub fn projects_using(component_id: &str) -> Result<Vec<String>> {
    let projects = project::list().unwrap_or_default();
    Ok(projects
        .iter()
        .filter(|p| project::has_component(p, component_id))
        .map(|p| p.id.clone())
        .collect())
}

/// Returns a map of component_id -> Vec<project_id> for all components used by projects.
pub fn shared_components() -> Result<std::collections::HashMap<String, Vec<String>>> {
    let projects = project::list().unwrap_or_default();
    let mut sharing: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for project in projects {
        for component_id in project::project_component_ids(&project) {
            sharing
                .entry(component_id)
                .or_default()
                .push(project.id.clone());
        }
    }

    Ok(sharing)
}

pub fn rename_component(id: &str, new_id: &str) -> Result<Component> {
    let resolved_new_id = crate::engine::identifier::slugify_id(new_id, "component_id")?;
    if resolved_new_id == id {
        return Err(crate::error::Error::validation_invalid_argument(
            "new_id",
            format!("Rename would not change component '{id}': '{new_id}' normalizes to '{resolved_new_id}'"),
            Some(new_id.to_string()),
            Some(vec!["Choose a name with a different normalized component ID; dots are removed from IDs".to_string()]),
        ));
    }
    if crate::component::inventory::registered_primary_by_id(&resolved_new_id)?.is_some() {
        return Err(crate::error::Error::validation_invalid_argument(
            "new_id",
            format!("Component '{resolved_new_id}' is already registered"),
            Some(new_id.to_string()),
            None,
        ));
    }
    // A checkout whose homeboy.json already declares the new ID has renamed the
    // component itself; the registration follows it rather than resolving the
    // old ID against a manifest that no longer declares it.
    let adopted = crate::component::inventory::registered_primary_by_id(id)?
        .filter(|registered| {
            crate::component::portable::try_discover_from_portable(std::path::Path::new(
                &registered.local_path,
            ))
            .ok()
            .flatten()
            .is_some_and(|declared| declared.id == resolved_new_id)
        })
        .map(|mut registered| {
            registered.id = resolved_new_id.clone();
            registered
        });
    let component = match adopted {
        Some(component) => component,
        None => crate::component::mutate_portable(id, |component| {
            component.id = resolved_new_id.clone();
            Ok(())
        })?,
    };
    crate::component::inventory::rename_standalone_registration(id, &component)?;
    update_project_references(id, &resolved_new_id)?;
    Ok(component)
}
