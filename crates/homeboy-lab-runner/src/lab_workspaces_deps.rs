//! Source-built CLI dependency discovery for lab workspaces.
//!
//! Collects candidate workspace paths from provider configs and component
//! contracts, and resolves source-built CLI dependencies by parsing bare module
//! imports so an un-syncable dependency fails preflight instead of the runner.
//!
//! Split out of `lab_workspaces.rs` to keep the workspace-mapping entry points
//! separate from the dependency-discovery internals.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use homeboy_core::{Error, Result};

use super::lab_workspaces::{ExtraLabWorkspace, LAB_EXTRA_WORKSPACES_JSON_ENV};
use super::preflight_remote_argv_path_translation;

pub(super) fn provider_config_candidate_paths(value: &serde_json::Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect_provider_config_candidate_paths(value, &mut paths);
    paths
}

pub(super) fn component_contract_candidate_paths(value: &serde_json::Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect_component_contract_candidate_paths(value, &mut paths);
    paths
}

pub(super) fn add_candidate_extra_workspace(
    candidate: &str,
    role: &str,
    source_canon: &Path,
    seen: &mut BTreeSet<PathBuf>,
    workspaces: &mut Vec<ExtraLabWorkspace>,
) -> Result<()> {
    add_candidate_extra_workspace_with_git_fetch_refs(
        candidate,
        role,
        source_canon,
        seen,
        workspaces,
        &[],
    )
}

pub(super) fn add_candidate_extra_workspace_with_git_fetch_refs(
    candidate: &str,
    role: &str,
    source_canon: &Path,
    seen: &mut BTreeSet<PathBuf>,
    workspaces: &mut Vec<ExtraLabWorkspace>,
    git_fetch_refs: &[String],
) -> Result<()> {
    let expanded = shellexpand::tilde(candidate).to_string();
    let path = Path::new(&expanded);
    let (workspace_path, snapshot_includes) = if path.is_dir() {
        (containing_checkout_or_dir(path)?, Vec::new())
    } else if path.is_file() {
        // Resolve symlinks before choosing what to sync. An installed CLI is
        // commonly a relative symlink (`bin/pi -> ../lib/.../cli.js`); syncing
        // the link's own parent ships a launcher without the siblings it loads,
        // so every readiness probe on the runner fails (#20281). Path remapping
        // already canonicalizes, so the runner path lands on the real target.
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let workspace_path = containing_checkout_or_parent(&resolved)?;
        let snapshot_includes = provider_config_file_snapshot_includes(&workspace_path, &resolved);
        (workspace_path, snapshot_includes)
    } else {
        return Ok(());
    };
    let canon = match workspace_path.canonicalize() {
        Ok(canon) => canon,
        Err(_) => return Ok(()),
    };
    // The primary workspace (and paths inside it) are already synced.
    if canon == source_canon || canon.starts_with(source_canon) {
        return Ok(());
    }
    if !seen.insert(canon.clone()) {
        if let Some(existing) = workspaces
            .iter_mut()
            .find(|workspace| workspace.path == canon)
        {
            for include in snapshot_includes {
                if !existing.snapshot_includes.contains(&include) {
                    existing.snapshot_includes.push(include);
                }
            }
            for git_ref in git_fetch_refs {
                if !existing.git_fetch_refs.contains(git_ref) {
                    existing.git_fetch_refs.push(git_ref.clone());
                }
            }
        }
        return Ok(());
    }
    workspaces.push(ExtraLabWorkspace {
        role: role.to_string(),
        path: canon,
        snapshot_includes,
        git_fetch_refs: git_fetch_refs.to_vec(),
        allow_dirty_lab_workspace: false,
        source_provenance: None,
    });
    Ok(())
}

pub(super) fn collect_provider_config_candidate_paths(
    value: &serde_json::Value,
    paths: &mut Vec<String>,
) {
    match value {
        serde_json::Value::String(text) if is_controller_path_like(text) => {
            paths.push(text.to_string());
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_provider_config_candidate_paths(item, paths);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_provider_config_candidate_paths(item, paths);
            }
        }
        _ => {}
    }
}

pub(super) fn collect_component_contract_candidate_paths(
    value: &serde_json::Value,
    paths: &mut Vec<String>,
) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_component_contract_candidate_paths(item, paths);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(contracts) = map.get("component_contracts") {
                collect_component_contract_paths(contracts, paths);
            }
            for item in map.values() {
                collect_component_contract_candidate_paths(item, paths);
            }
        }
        _ => {}
    }
}

pub(super) fn collect_component_contract_paths(value: &serde_json::Value, paths: &mut Vec<String>) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_component_contract_paths(item, paths);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(path) = map
                .get("path")
                .and_then(serde_json::Value::as_str)
                .filter(|path| is_controller_path_like(path))
            {
                paths.push(path.to_string());
            }
        }
        _ => {}
    }
}

pub(super) fn is_controller_path_like(value: &str) -> bool {
    value.starts_with('/') || value.starts_with("~/")
}

pub(super) fn provider_config_source_cli_files(value: &serde_json::Value) -> Vec<PathBuf> {
    provider_config_candidate_paths(value)
        .into_iter()
        .map(|candidate| shellexpand::tilde(&candidate).to_string())
        .map(PathBuf::from)
        .filter(|path| path.is_file() && is_node_cli_file(path))
        .collect()
}

pub(super) fn is_node_cli_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("js" | "mjs" | "cjs")
    )
}

pub(super) fn containing_checkout_or_parent(path: &Path) -> Result<PathBuf> {
    let dir = path.parent().unwrap_or(path);
    if let Ok(root) = homeboy_core::git::run_git_trimmed(dir, &["rev-parse", "--show-toplevel"]) {
        return Ok(PathBuf::from(root));
    }
    canonical_existing_dir(&dir.display().to_string(), "provider_config")
}

fn containing_checkout_or_dir(path: &Path) -> Result<PathBuf> {
    if let Ok(root) = homeboy_core::git::run_git_trimmed(path, &["rev-parse", "--show-toplevel"]) {
        return Ok(PathBuf::from(root));
    }
    canonical_existing_dir(&path.display().to_string(), "provider_config")
}

pub(super) fn bare_module_imports(content: &str) -> BTreeSet<String> {
    let mut imports = BTreeSet::new();
    for marker in [
        "from '",
        "from \"",
        "require('",
        "require(\"",
        "import('",
        "import(\"",
    ] {
        collect_imports_after_marker(content, marker, &mut imports);
    }
    imports
        .into_iter()
        .filter(|specifier| {
            !specifier.starts_with('.')
                && !specifier.starts_with('/')
                && !is_builtin_module_specifier(specifier)
        })
        .collect()
}

pub(super) fn is_builtin_module_specifier(specifier: &str) -> bool {
    let specifier = specifier.strip_prefix("node:").unwrap_or(specifier);
    matches!(
        specifier,
        "assert"
            | "buffer"
            | "child_process"
            | "crypto"
            | "events"
            | "fs"
            | "http"
            | "https"
            | "module"
            | "os"
            | "path"
            | "process"
            | "stream"
            | "url"
            | "util"
    )
}

pub(super) fn collect_imports_after_marker(
    content: &str,
    marker: &str,
    imports: &mut BTreeSet<String>,
) {
    let quote = marker.chars().last().unwrap_or('\'');
    let mut rest = content;
    while let Some(index) = rest.find(marker) {
        let after = &rest[index + marker.len()..];
        if let Some(end) = after.find(quote) {
            imports.insert(after[..end].to_string());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
}

pub(super) fn accepted_extra_lab_workspaces() -> Result<Vec<ExtraLabWorkspace>> {
    let paths: Vec<String> = match std::env::var(LAB_EXTRA_WORKSPACES_JSON_ENV) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|err| {
            Error::validation_invalid_argument(
                LAB_EXTRA_WORKSPACES_JSON_ENV,
                format!("{LAB_EXTRA_WORKSPACES_JSON_ENV} must be a JSON array of paths: {err}"),
                Some(raw),
                None,
            )
        })?,
        _ => Vec::new(),
    };
    paths
        .into_iter()
        .map(|path| {
            Ok(ExtraLabWorkspace {
                role: "extra".to_string(),
                path: canonical_existing_dir(&path, "extra_workspace")?,
                snapshot_includes: Vec::new(),
                git_fetch_refs: Vec::new(),
                allow_dirty_lab_workspace: false,
                source_provenance: None,
            })
        })
        .collect()
}

pub(super) fn discovered_validation_dependency_workspaces(
    source_path: &Path,
    settings: &[(String, serde_json::Value)],
) -> Result<Vec<ExtraLabWorkspace>> {
    let mut workspaces = Vec::new();
    for dependency in
        homeboy_core::hygiene::effective_validation_dependency_ids(source_path, settings)?
    {
        let path =
            homeboy_core::hygiene::resolve_validation_dependency_path(source_path, &dependency)?;
        if homeboy_core::hygiene::validation_dependency_is_in_source_repository(source_path, &path)
        {
            continue;
        }
        workspaces.push(ExtraLabWorkspace {
            role: "dependency".to_string(),
            path,
            snapshot_includes: Vec::new(),
            git_fetch_refs: Vec::new(),
            allow_dirty_lab_workspace: false,
            source_provenance: None,
        });
    }

    Ok(workspaces)
}

pub(crate) fn take_validation_dependency_settings(
    args: &[String],
) -> Result<(Vec<String>, Option<Vec<(String, serde_json::Value)>>)> {
    let mut retained = Vec::with_capacity(args.len());
    let mut selected = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            retained.push(arg.clone());
            retained.extend(iter.cloned());
            break;
        }
        if arg != "--homeboy-validation-dependencies-json" {
            retained.push(arg.clone());
            continue;
        }
        let raw = iter.next().ok_or_else(|| {
            Error::validation_invalid_argument(
                "homeboy-validation-dependencies-json",
                "missing effective validation dependency setting value",
                None,
                None,
            )
        })?;
        let value = serde_json::from_str(raw).map_err(|error| {
            Error::validation_invalid_argument(
                "validation_dependencies",
                format!("invalid effective validation dependency setting: {error}"),
                Some(raw.clone()),
                None,
            )
        })?;
        selected = Some(vec![("validation_dependencies".to_string(), value)]);
    }
    Ok((retained, selected))
}

pub(super) fn canonical_existing_dir(path: &str, field: &str) -> Result<PathBuf> {
    let expanded = shellexpand::tilde(path).to_string();
    let path = Path::new(&expanded);
    if !path.is_dir() {
        return Err(Error::validation_invalid_argument(
            field,
            format!("Runner workspace path must be an existing directory: {expanded}"),
            Some(expanded),
            None,
        ));
    }
    path.canonicalize().map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some("canonicalize runner workspace path".to_string()),
        )
    })
}

pub(super) fn provider_config_file_snapshot_includes(
    workspace_path: &Path,
    file_path: &Path,
) -> Vec<String> {
    let workspace_path = workspace_path
        .canonicalize()
        .unwrap_or_else(|_| workspace_path.to_path_buf());
    let file_path = file_path
        .canonicalize()
        .unwrap_or_else(|_| file_path.to_path_buf());
    let Ok(relative) = file_path.strip_prefix(&workspace_path) else {
        return Vec::new();
    };
    let Some(parent) = relative.parent() else {
        return Vec::new();
    };
    let parent = parent.display().to_string();
    if parent.is_empty() {
        return Vec::new();
    }
    vec![parent.clone(), format!("{parent}/**")]
}

/// Path-translation preflight for a runtime-overlay install step. The overlay
/// artifact has already been synced to a runner-side remote path and the opaque
/// install command runs with the resolved remote workdir as cwd. Assert that no
/// controller-local workspace path survived un-translated into the install argv
/// before handing it to the runner, so a missed remap fails loudly here instead
/// of installing against a non-existent local path. Kept ecosystem-agnostic:
/// the command is opaque config data and is only checked for stray local paths.
pub(super) fn preflight_runtime_overlay_install_argv(
    runner_id: &str,
    command: &[String],
    local_path: &Path,
    remote_workdir: &str,
) -> Result<()> {
    preflight_remote_argv_path_translation(
        "Lab runtime-overlay install",
        runner_id,
        command,
        local_path,
        remote_workdir,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_validation_dependency_setting_selects_the_staged_workspace() {
        let root = tempfile::tempdir().expect("workspace root");
        let source = root.path().join("source");
        let selected = root.path().join("selected");
        std::fs::create_dir_all(&source).expect("source");
        std::fs::create_dir_all(&selected).expect("selected dependency");
        std::fs::write(
            source.join("homeboy.json"),
            r#"{"validation_dependencies":["dirty-manifest"]}"#,
        )
        .expect("manifest");
        let args = vec![
            "homeboy".to_string(),
            "review".to_string(),
            "test".to_string(),
            "--homeboy-validation-dependencies-json".to_string(),
            serde_json::json!([selected]).to_string(),
        ];

        let workspaces = discovered_validation_dependency_workspaces(
            &source,
            &take_validation_dependency_settings(&args)
                .expect("settings")
                .1
                .unwrap_or_default(),
        )
        .expect("discover selected dependency");

        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].path, selected.canonicalize().unwrap());
    }
}
