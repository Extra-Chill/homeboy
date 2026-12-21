//! Lab workspace roots this host has materialized workspaces into.
//!
//! A controller names a runner's workspace root in its own runner config; the
//! runner host only ever sees absolute workspace paths. The runner-side commit
//! records the parent of each `_lab_workspaces` directory here, so this host's
//! own `cleanup` inventory and automatic retention can reach them. Each root is
//! addressable as a local runner named by [`lab_host_runner_id`].

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use homeboy_core::error::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::{Runner, RunnerKind};

const REGISTRY_FILE: &str = "lab-workspace-roots.json";
const REGISTRY_SCHEMA: &str = "homeboy/lab-workspace-roots/v1";
const RUNNER_ID_PREFIX: &str = "lab-host-";
const LAB_WORKSPACES_DIR: &str = "_lab_workspaces";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    schema: String,
    roots: BTreeSet<String>,
}

fn registry_path(data: &Path) -> PathBuf {
    data.join(REGISTRY_FILE)
}

fn read_registry(data: &Path) -> Registry {
    fs::read(registry_path(data))
        .ok()
        .and_then(|contents| serde_json::from_slice::<Registry>(&contents).ok())
        .filter(|registry| registry.schema == REGISTRY_SCHEMA)
        .unwrap_or_default()
}

/// The workspace root that owns `remote_path`, when it is a direct child of a
/// `_lab_workspaces` directory.
fn workspace_root_of(remote_path: &Path) -> Option<&Path> {
    let lab_workspaces = remote_path.parent()?;
    (lab_workspaces.file_name()? == LAB_WORKSPACES_DIR)
        .then(|| lab_workspaces.parent())
        .flatten()
        .filter(|root| root.is_absolute())
}

/// Record the root of a workspace this host just materialized.
pub(crate) fn record_lab_workspace_in(data: &Path, remote_path: &Path) -> Result<()> {
    let Some(root) = workspace_root_of(remote_path) else {
        return Ok(());
    };
    let root = root.display().to_string();
    let mut registry = read_registry(data);
    if registry.roots.contains(&root) {
        return Ok(());
    }
    registry.schema = REGISTRY_SCHEMA.to_string();
    registry.roots.insert(root);
    fs::create_dir_all(data)
        .map_err(|error| Error::internal_io(error.to_string(), Some(data.display().to_string())))?;
    let path = registry_path(data);
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let contents = serde_json::to_vec_pretty(&registry)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    fs::write(&temporary, contents)
        .and_then(|()| fs::rename(&temporary, &path))
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))
}

/// Best effort: a registry write must never fail the materialization it follows.
pub fn record_lab_workspace(remote_path: &str) {
    if let Ok(data) = homeboy_core::paths::homeboy_data() {
        let _ = record_lab_workspace_in(&data, Path::new(remote_path));
    }
}

/// Workspace roots this host has materialized Lab workspaces into.
pub fn lab_host_workspace_roots() -> Result<Vec<String>> {
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    Ok(read_registry(roots.data()).roots.into_iter().collect())
}

/// The stable local runner id that addresses one recorded root.
pub fn lab_host_runner_id(root: &str) -> String {
    let digest = sha2::Sha256::digest(root.as_bytes());
    let hex = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{RUNNER_ID_PREFIX}{hex}")
}

/// The local runner for a recorded root, when `id` names one.
pub(crate) fn lab_host_runner_in_roots(
    roots: &homeboy_core::paths::PathRoots,
    id: &str,
) -> Option<Runner> {
    if !id.starts_with(RUNNER_ID_PREFIX) {
        return None;
    }
    let root = read_registry(roots.data())
        .roots
        .into_iter()
        .find(|root| lab_host_runner_id(root) == id)?;
    Some(Runner {
        id: id.to_string(),
        kind: RunnerKind::Local,
        workspace_root: Some(root),
        ..crate::builtin_local_runner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_roots_of_lab_workspaces_and_resolves_them_as_local_runners() {
        crate::test_support::with_isolated_home(|_| {
            let roots = homeboy_core::paths::PathRoots::from_environment().unwrap();
            record_lab_workspace_in(
                roots.data(),
                Path::new("/srv/lab/_lab_workspaces/repo-0123456789ab"),
            )
            .unwrap();
            // Not a Lab workspace: nothing recorded.
            record_lab_workspace_in(roots.data(), Path::new("/srv/other/repo")).unwrap();

            assert_eq!(lab_host_workspace_roots().unwrap(), vec!["/srv/lab"]);
            let id = lab_host_runner_id("/srv/lab");
            let runner = crate::load(&id).expect("recorded root loads as a runner");
            assert_eq!(runner.kind, RunnerKind::Local);
            assert_eq!(runner.workspace_root.as_deref(), Some("/srv/lab"));
            assert!(crate::load("lab-host-000000000000").is_err());
        });
    }
}
