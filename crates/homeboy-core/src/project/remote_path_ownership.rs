//! One owner per effective server installation path within a project.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::component::Component;
use crate::error::{Error, Result};

use super::{resolve_effective_remote_path, Project};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePathConflict {
    pub server_id: String,
    pub remote_path: String,
    pub components: Vec<RemotePathClaimant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePathClaimant {
    pub id: String,
    pub local_path: String,
}

impl std::fmt::Display for RemotePathConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Remote path collision at {}:{}: ",
            self.server_id, self.remote_path
        )?;
        for (index, component) in self.components.iter().enumerate() {
            if index > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{} ({})", component.id, component.local_path)?;
        }
        Ok(())
    }
}

/// Group resolved server targets. Provider targets and unresolved paths have
/// their own validation; neither is evidence of a shared server directory.
pub fn remote_path_conflicts<'a>(
    project: &Project,
    base_path: &str,
    components: impl IntoIterator<Item = &'a Component>,
) -> Vec<RemotePathConflict> {
    let Some(server_id) = &project.server_id else {
        return Vec::new();
    };
    let mut owners = BTreeMap::<_, BTreeMap<_, _>>::new();
    for component in components {
        if !component.is_active_lifecycle()
            || project.remote_path_aliases.contains_key(&component.id)
        {
            continue;
        }
        if let Ok(path) = resolve_effective_remote_path(project, component, base_path) {
            owners
                .entry(normalize_path(&path))
                .or_default()
                .insert(&component.id, &component.local_path);
        }
    }
    owners
        .into_iter()
        .filter(|(_, claims)| claims.len() > 1)
        .map(|(remote_path, claims)| RemotePathConflict {
            server_id: server_id.clone(),
            remote_path,
            components: claims
                .into_iter()
                .map(|(id, local_path)| RemotePathClaimant {
                    id: id.clone(),
                    local_path: local_path.clone(),
                })
                .collect(),
        })
        .collect()
}

// Normalize Unix path spelling, not the remote filesystem. In particular,
// collapsing `..` would be incorrect when the previous segment is a symlink.
fn normalize_path(path: &str) -> String {
    let segments = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    if path.starts_with('/') {
        format!("/{}", segments.join("/"))
    } else {
        segments.join("/")
    }
}

impl Project {
    /// Resolve a read-only name to its owner. Declarations must be validated
    /// before selection; chains and cycles are not supported.
    pub fn remote_path_owner<'a>(&'a self, id: &'a str) -> &'a str {
        self.remote_path_aliases.get(id).map_or(id, String::as_str)
    }

    pub fn validate_remote_path_aliases(&self) -> Result<()> {
        let mut aliases: Vec<_> = self.remote_path_aliases.iter().collect();
        aliases.sort_unstable();
        for (alias, owner) in aliases {
            let attached = |id| self.components.iter().find(|component| &component.id == id);
            if self.remote_path_aliases.contains_key(owner)
                || !attached(alias)
                    .is_some_and(|component| !component.selects_deployment_provider())
                || !attached(owner)
                    .is_some_and(|component| !component.selects_deployment_provider())
            {
                return Err(Error::validation_invalid_argument(
                    "remote_path_aliases",
                    format!("Read-only alias '{alias}' must point directly to a different attached server component; '{owner}' is not a valid canonical owner"),
                    Some(self.id.clone()),
                    None,
                ));
            }
        }
        Ok(())
    }
}
