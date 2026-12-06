//! Runner-side rig source installation and removal.
//!
//! Cohesive group extracted from the rig materialization root: building the
//! runner-side `rig install` (and its `list`/`remove` source subcommands) dispatches, parsing installed source
//! metadata, and validating installed source paths. Kept in a sibling module so
//! the root stays under the structural item-count threshold (#5241).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::shell_quote::shell_arg;
use homeboy_core::{Error, Result};
use homeboy_rig::install::RigSourceMetadata;

use super::super::{
    exec, RunnerCapabilityPreflight, RunnerExecOptions, RunnerExecOutput, RunnerRequiredTool,
};

/// Capability-parity contract for the runner-side `rig install` dispatch.
///
/// The install command is executed by the runner's `homeboy` binary, so the
/// runner must expose the `homeboy` tool. `exec` short-circuits this preflight
/// for local runners and for SSH runners that already advertise the tool, so it
/// is behavior-preserving on a provisioned runner and fails loudly before a
/// remote run that would otherwise error mid-dispatch (#5285).
pub(super) fn rig_install_capability_preflight() -> RunnerCapabilityPreflight {
    RunnerCapabilityPreflight {
        required_toolchain_probes: Vec::new(),
        command: "rig.install".to_string(),
        required_tools: vec![RunnerRequiredTool::homeboy()],
        required_commands: Vec::new(),
        required_tool_capabilities: Vec::new(),
        required_components: Vec::new(),
        required_env: Vec::new(),
        timeout: None,
    }
}

pub(super) fn remote_package_path(
    rig_id: &str,
    source_root: &str,
    package_path: &str,
    remote_source_root: &str,
) -> Result<String> {
    let source_root = Path::new(source_root);
    let package_path = Path::new(package_path);
    let relative = package_path.strip_prefix(source_root).map_err(|_| {
        Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its package path cannot be remapped from the synced worktree"
            ),
            Some(package_path.display().to_string()),
            Some(vec![
                format!("synced worktree: {}", source_root.display()),
                "Reinstall the rig from a package inside the declared worktree before using --runner."
                    .to_string(),
            ]),
        )
    })?;
    Ok(Path::new(remote_source_root)
        .join(relative)
        .to_string_lossy()
        .to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ResolvedInstalledRigSource {
    /// The complete worktree copied to the runner.
    pub snapshot_root: String,
    /// The declared local package authority boundary.
    pub source_root: String,
    pub package_path: String,
}

/// Resolve installed local-source metadata before staging it for Lab.
///
/// Relative paths are meaningful only below the repository or worktree chosen
/// for this dispatch. Absolute paths preserve the installed package behavior.
pub(super) fn resolve_installed_rig_source(
    rig_id: &str,
    source_root: Option<&str>,
    package_path: &str,
    declared_source_root: &str,
) -> Result<ResolvedInstalledRigSource> {
    let source_root = source_root.unwrap_or(package_path);
    let source_is_relative = Path::new(source_root).is_relative();
    let package_is_relative = Path::new(package_path).is_relative();
    let declared_root = if source_is_relative || package_is_relative {
        Some(resolve_declared_source_root(rig_id, declared_source_root)?)
    } else {
        None
    };

    let declared_source = if source_is_relative {
        canonical_source_path(rig_id, "source root", source_root, declared_root.as_deref())?
    } else {
        canonical_source_path(rig_id, "source root", source_root, None)?
    };
    let package_path = canonical_source_path(
        rig_id,
        "package path",
        package_path,
        declared_root.as_deref(),
    )?;

    if let Some(declared_root) = declared_root.as_deref() {
        validate_relative_metadata_within_worktree(
            rig_id,
            "source root",
            &declared_source,
            declared_root,
        )?;
        validate_relative_metadata_within_worktree(
            rig_id,
            "package path",
            &package_path,
            declared_root,
        )?;
    }

    if declared_source.is_file() && package_path != declared_source {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its installed package path differs from the declared rig.json source root"
            ),
            Some(package_path.display().to_string()),
            Some(vec![format!(
                "declared rig.json source root: {}",
                declared_source.display()
            )]),
        ));
    }

    let snapshot_root = if source_is_relative {
        // Materialize the declared worktree so package dependencies and
        // templates outside a nested rig directory remain available.
        declared_root
            .as_ref()
            .expect("relative source requires declared root")
            .clone()
    } else {
        declared_source.clone()
    };
    let snapshot_root = source_directory(snapshot_root);
    let source_root = source_directory(declared_source);
    let package_path = package_directory(rig_id, package_path)?;

    if !package_path.starts_with(&source_root) {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its installed package path is outside the declared source root"
            ),
            Some(package_path.display().to_string()),
            Some(vec![format!("declared source root: {}", source_root.display())]),
        ));
    }

    Ok(ResolvedInstalledRigSource {
        snapshot_root: snapshot_root.display().to_string(),
        source_root: source_root.display().to_string(),
        package_path: package_path.display().to_string(),
    })
}

pub(super) fn selected_spec_path(
    rig_id: &str,
    metadata: &RigSourceMetadata,
    source: &ResolvedInstalledRigSource,
    primary_path: &str,
) -> Result<PathBuf> {
    let declared_root = if Path::new(&metadata.rig_path).is_relative() {
        Some(resolve_declared_source_root(rig_id, primary_path)?)
    } else {
        None
    };
    let spec = canonical_source_path(
        rig_id,
        "spec path",
        &metadata.rig_path,
        declared_root.as_deref(),
    )?;
    if !spec.is_file() || !spec.starts_with(&source.package_path) {
        return Err(selection_error(
            rig_id,
            metadata,
            "recorded spec is outside the selected package or missing",
        ));
    }
    Ok(spec)
}

fn selection_error(rig_id: &str, metadata: &RigSourceMetadata, reason: &str) -> Error {
    Error::validation_invalid_argument(
        "rig",
        format!("Cannot materialize installed rig `{rig_id}`: {reason}"),
        Some(metadata.package_path.clone()),
        Some(vec![format!(
            "Reinstall the selected source before offloading: homeboy rig install {} --id {} --reinstall",
            shell_arg(&metadata.package_path), shell_arg(rig_id)
        )]),
    )
}

pub(super) fn installed_rig_path_from_stdout(
    runner_id: &str,
    stdout: &str,
    rig_id: &str,
    expected_spec: Option<&str>,
) -> Result<Option<String>> {
    let value = serde_json::from_str::<serde_json::Value>(stdout).ok();
    let receipt = value.as_ref().and_then(|value| {
        let data = value.get("data").unwrap_or(value);
        data.get("payload")
            .unwrap_or(data)
            .get("installed")?
            .as_array()?
            .iter()
            .find(|installed| installed["id"].as_str() == Some(rig_id))
    });
    let path = receipt
        .and_then(|installed| installed["path"].as_str())
        .filter(|path| !path.trim().is_empty());
    if let Some(expected) = expected_spec {
        // Runners older than the spec-digest receipt report the install
        // without `spec_sha256`; that is a runner version gap, not a mismatch.
        if let Some(receipt) = receipt.filter(|_| path.is_some()) {
            if receipt
                .get("spec_sha256")
                .is_none_or(|value| value.is_null())
            {
                return Err(Error::runner_capability_missing(
                    runner_id,
                    format!("verify installed spec for rig `{rig_id}`"),
                    vec!["rig_install_spec_sha256".to_string()],
                    Vec::new(),
                )
                .with_hint(format!(
                    "Upgrade the runner's Homeboy so `rig install` reports `spec_sha256`: homeboy runner refresh-homeboy {}",
                    shell_arg(runner_id)
                )));
            }
        }
        if path.is_none()
            || receipt.and_then(|installed| installed["spec_sha256"].as_str()) != Some(expected)
        {
            return Err(Error::validation_invalid_argument(
                "rig",
                format!("Runner install did not verify the selected spec for rig `{rig_id}`"),
                Some(rig_id.to_string()),
                Some(vec!["Refresh the runner Homeboy binary and check the selected package before retrying.".to_string()]),
            ));
        }
    }
    Ok(path.map(str::to_string))
}

fn source_directory(path: PathBuf) -> PathBuf {
    if path.is_file() {
        path.parent().expect("source file has parent").to_path_buf()
    } else {
        path
    }
}

fn validate_relative_metadata_within_worktree(
    rig_id: &str,
    label: &str,
    path: &Path,
    declared_worktree: &Path,
) -> Result<()> {
    if path.starts_with(declared_worktree) {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "rig",
        format!(
            "runner dispatch cannot materialize rig `{rig_id}` because its relative {label} resolves outside the declared worktree"
        ),
        Some(path.display().to_string()),
        Some(vec![
            format!("declared worktree: {}", declared_worktree.display()),
            "Replace the escaping symlink or reinstall the rig from a package inside the declared worktree."
                .to_string(),
        ]),
    ))
}

fn package_directory(rig_id: &str, path: PathBuf) -> Result<PathBuf> {
    if !path.is_file() {
        return Ok(path);
    }
    if path.file_name().is_none_or(|name| name != "rig.json") {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its installed package path is a file other than rig.json"
            ),
            Some(path.display().to_string()),
            None,
        ));
    }
    Ok(path.parent().expect("rig file has parent").to_path_buf())
}

fn resolve_declared_source_root(rig_id: &str, declared_source_root: &str) -> Result<PathBuf> {
    if declared_source_root.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize relative rig source metadata for `{rig_id}` without a declared repository or worktree context"
            ),
            None,
            Some(vec![
                "Run the command from the source checkout or pass --path <source-worktree>.".to_string(),
            ]),
        ));
    }
    canonical_source_path(rig_id, "declared source root", declared_source_root, None)
}

fn canonical_source_path(
    rig_id: &str,
    label: &str,
    path: &str,
    relative_root: Option<&Path>,
) -> Result<PathBuf> {
    let path = Path::new(path);
    if path.is_relative()
        && path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its relative {label} escapes the declared source root"
            ),
            Some(path.display().to_string()),
            None,
        ));
    }
    let candidate = match relative_root {
        Some(root) if path.is_relative() => root.join(path),
        _ => path.to_path_buf(),
    };
    candidate.canonicalize().map_err(|error| {
        Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch cannot materialize rig `{rig_id}` because its installed {label} does not exist"
            ),
            Some(candidate.display().to_string()),
            Some(vec![error.to_string()]),
        )
    })
}

/// Run a runner-side `rig install <list|remove> <args...>` command, returning its captured
/// output and exit code. Extracted so the list/remove dispatches in
/// `remove_runner_installed_rig_source` share one `RunnerExecOptions`
/// construction instead of duplicating the boilerplate (#5283).
fn exec_runner_rig_sources_command(
    runner_id: &str,
    command_path: &str,
    remote_cwd: &str,
    registry_root: &str,
    args: &[&str],
) -> Result<(RunnerExecOutput, i32)> {
    exec(
        runner_id,
        RunnerExecOptions::command(runner_rig_sources_command(command_path, args))
            .with_cwd(remote_cwd)
            .with_env(rig_registry_env(registry_root)),
    )
}

pub(super) fn runner_rig_sources_command(command_path: &str, args: &[&str]) -> Vec<String> {
    let mut command = vec![
        command_path.to_string(),
        "rig".to_string(),
        "install".to_string(),
    ];
    command.extend(args.iter().map(|arg| arg.to_string()));
    command
}

pub(super) fn runner_rig_install_command(
    command_path: &str,
    source: &str,
    rig_id: &str,
) -> Vec<String> {
    vec![
        command_path.to_string(),
        "rig".to_string(),
        "install".to_string(),
        source.to_string(),
        "--id".to_string(),
        rig_id.to_string(),
        "--copy-local-source".to_string(),
    ]
}

pub(super) fn rig_registry_env(registry_root: &str) -> HashMap<String, String> {
    HashMap::from([(
        homeboy_core::paths::RIG_REGISTRY_ROOT_ENV.to_string(),
        registry_root.to_string(),
    )])
}

pub(super) fn remove_runner_installed_rig_source(
    runner_id: &str,
    command_path: &str,
    remote_cwd: &str,
    registry_root: &str,
    rig_id: &str,
) -> Result<Option<String>> {
    let (list_output, list_exit_code) = exec_runner_rig_sources_command(
        runner_id,
        command_path,
        remote_cwd,
        registry_root,
        &["list", "--json"],
    )?;
    if list_exit_code != 0 {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!(
                "runner dispatch could not inspect installed rig sources on runner `{runner_id}`"
            ),
            Some(rig_id.to_string()),
            Some(vec![list_output.stderr.trim().to_string()]),
        ));
    }

    let Some(selector) = installed_source_selector_for_rig(&list_output.stdout, rig_id)? else {
        return Ok(None);
    };

    let (remove_output, remove_exit_code) = exec_runner_rig_sources_command(
        runner_id,
        command_path,
        remote_cwd,
        registry_root,
        &["remove", selector.as_str()],
    )?;
    if remove_exit_code != 0 {
        return Err(Error::validation_invalid_argument(
            "rig",
            format!("runner dispatch could not remove stale rig source for `{rig_id}` on runner `{runner_id}`"),
            Some(rig_id.to_string()),
            Some(vec![remove_output.stderr.trim().to_string()]),
        ));
    }

    Ok(Some(selector))
}

fn installed_source_selector_for_rig(stdout: &str, rig_id: &str) -> Result<Option<String>> {
    let value: serde_json::Value = serde_json::from_str(stdout).map_err(|e| {
        Error::validation_invalid_json(
            e,
            Some("parse runner rig install list output".to_string()),
            Some(stdout.chars().take(200).collect()),
        )
    })?;
    let sources = value
        .pointer("/data/payload/payload/sources")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    for source in sources {
        let has_rig = source
            .get("rigs")
            .and_then(|rigs| rigs.as_array())
            .is_some_and(|rigs| {
                rigs.iter().any(|rig| {
                    rig.get("id")
                        .and_then(|id| id.as_str())
                        .is_some_and(|id| id == rig_id)
                })
            });
        if !has_rig {
            continue;
        }
        for key in ["package_path", "package_id", "source"] {
            if let Some(selector) = source.get(key).and_then(|value| value.as_str()) {
                if !selector.trim().is_empty() {
                    return Ok(Some(selector.to_string()));
                }
            }
        }
    }

    Ok(None)
}

pub(super) fn validate_installed_rig_source(
    rig_id: &str,
    source_root: &str,
    package_path: &str,
) -> Result<()> {
    if Path::new(source_root).is_dir() {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        "rig",
        format!(
            "runner dispatch cannot materialize rig `{rig_id}` because its installed source metadata points at a missing path"
        ),
        Some(source_root.to_string()),
        Some(vec![
            format!(
                "Repair the rig source metadata with: homeboy rig install {} --id {} --reinstall",
                shell_arg(package_path),
                shell_arg(rig_id)
            ),
            format!(
                "Or remove the stale source metadata with: homeboy rig install remove {}",
                shell_arg(package_path)
            ),
            "Run `homeboy rig install list` to inspect installed rig sources.".to_string(),
        ]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_rig_commands_and_env_share_the_admitted_registry_root() {
        let root = "/runner/app-homeboy-artifacts/rig-registry";
        assert_eq!(
            runner_rig_sources_command("homeboy", &["list", "--json"]),
            vec!["homeboy", "rig", "install", "list", "--json"]
        );
        assert_eq!(
            runner_rig_sources_command("homeboy", &["remove", "old-source"]),
            vec!["homeboy", "rig", "install", "remove", "old-source"]
        );
        assert_eq!(
            runner_rig_install_command("homeboy", "/runner/source", "fixture"),
            vec![
                "homeboy",
                "rig",
                "install",
                "/runner/source",
                "--id",
                "fixture",
                "--copy-local-source"
            ]
        );
        assert_eq!(
            rig_registry_env(root).get(homeboy_core::paths::RIG_REGISTRY_ROOT_ENV),
            Some(&root.to_string())
        );
    }

    #[test]
    fn installed_source_selector_returns_package_path_only_for_a_matching_rig() {
        let stdout = serde_json::json!({
            "success": true,
            "data": {
                "variant": "sources",
                "payload": {
                    "command": "rig.install.list",
                    "variant": "list",
                    "payload": {
                        "sources": [{
                            "source": "/runner/old-source",
                            "package_id": "old-source",
                            "package_path": "/runner/old-source",
                            "rigs": [{ "id": "target-rig" }]
                        }]
                    }
                }
            }
        })
        .to_string();

        assert_eq!(
            installed_source_selector_for_rig(&stdout, "target-rig").unwrap(),
            Some("/runner/old-source".to_string())
        );
        assert_eq!(
            installed_source_selector_for_rig(&stdout, "other-rig").unwrap(),
            None
        );
    }

    #[test]
    fn stale_installed_rig_source_metadata_suggests_reinstall() {
        let err = validate_installed_rig_source(
            "woocommerce-performance",
            "/missing/homeboy-rigs/woocommerce/woocommerce",
            "/Users/user/Developer/sample-rigs@issue-323-runtime-fresh/sample-plugin/sample-plugin",
        )
        .expect_err("missing source should fail");

        assert!(err.message.contains("installed source metadata"));
        assert_eq!(err.details["field"], "rig");
        let hints = err.details["tried"]
            .as_array()
            .expect("tried hints")
            .iter()
            .filter_map(|hint| hint.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(hints.contains("homeboy rig install"));
        assert!(hints.contains("--id woocommerce-performance --reinstall"));
        assert!(hints.contains("homeboy rig install list"));
    }

    #[test]
    fn relative_rig_source_resolves_from_declared_worktree_for_lab_materialization() {
        let worktree = tempfile::tempdir().expect("worktree");
        let rig_file = worktree.path().join("rigs/fixture-matrix/rig.json");
        std::fs::create_dir_all(rig_file.parent().expect("rig parent")).expect("rig parent");
        std::fs::write(&rig_file, "{}").expect("rig file");

        let resolved = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/fixture-matrix/rig.json"),
            "rigs/fixture-matrix/rig.json",
            &worktree.path().display().to_string(),
        )
        .expect("relative source resolves from declared worktree");

        assert_eq!(
            resolved.snapshot_root,
            worktree
                .path()
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(
            resolved.package_path,
            rig_file
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(
            remote_package_path(
                "fixture-matrix",
                &resolved.snapshot_root,
                &resolved.package_path,
                "/runner/worktree"
            )
            .unwrap(),
            "/runner/worktree/rigs/fixture-matrix"
        );
    }

    #[test]
    fn relative_rig_source_rejects_missing_context_missing_package_and_traversal() {
        let worktree = tempfile::tempdir().expect("worktree");
        std::fs::create_dir_all(worktree.path().join("rigs/fixture-matrix")).expect("source root");
        let worktree = worktree.path().display().to_string();
        let cases = [
            (
                "rigs/fixture-matrix",
                "rigs/fixture-matrix",
                "",
                "declared repository or worktree context",
            ),
            (
                "rigs/fixture-matrix",
                "rigs/fixture-matrix/rig.json",
                worktree.as_str(),
                "package path does not exist",
            ),
            (
                "../outside",
                "../outside",
                worktree.as_str(),
                "escapes the declared source root",
            ),
        ];

        for (source_root, package, context, message) in cases {
            let error =
                resolve_installed_rig_source("fixture-matrix", Some(source_root), package, context)
                    .expect_err("unresolvable relative source rejects");
            assert!(error.message.contains(message), "{}", error.message);
        }
    }

    #[test]
    fn file_valued_source_root_rejects_sibling_package() {
        let worktree = tempfile::tempdir().expect("worktree");
        let declared_rig = worktree.path().join("rigs/fixture-matrix/rig.json");
        let sibling_rig = worktree.path().join("rigs/other/rig.json");
        std::fs::create_dir_all(declared_rig.parent().expect("declared parent"))
            .expect("declared parent");
        std::fs::create_dir_all(sibling_rig.parent().expect("sibling parent"))
            .expect("sibling parent");
        std::fs::write(&declared_rig, "{}").expect("declared rig");
        std::fs::write(&sibling_rig, "{}").expect("sibling rig");

        let error = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/fixture-matrix/rig.json"),
            "rigs/other/rig.json",
            &worktree.path().display().to_string(),
        )
        .expect_err("file-valued source root must not authorize sibling packages");

        assert!(error.message.contains("differs from the declared rig.json"));
    }

    #[test]
    fn directory_source_root_authorizes_nested_package_but_not_sibling() {
        let worktree = tempfile::tempdir().expect("worktree");
        let source_root = worktree.path().join("rigs/a");
        let nested_package = source_root.join("nested");
        let sibling_package = worktree.path().join("rigs/b");
        std::fs::create_dir_all(&nested_package).expect("nested package");
        std::fs::create_dir_all(&sibling_package).expect("sibling package");

        let resolved = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/a"),
            "rigs/a/nested",
            &worktree.path().display().to_string(),
        )
        .expect("nested package is authorized by declared source directory");
        assert_eq!(
            resolved.snapshot_root,
            worktree
                .path()
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        assert_eq!(
            resolved.source_root,
            source_root.canonicalize().unwrap().display().to_string()
        );

        let error = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/a"),
            "rigs/b",
            &worktree.path().display().to_string(),
        )
        .expect_err("sibling package is outside declared source directory");
        assert!(error.message.contains("outside the declared source root"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_source_root_rejects_symlinked_sibling_package() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().expect("worktree");
        std::fs::create_dir_all(worktree.path().join("rigs/a")).expect("source package");
        std::fs::create_dir_all(worktree.path().join("rigs/b")).expect("sibling package");
        symlink(
            worktree.path().join("rigs/a"),
            worktree.path().join("rigs/a-link"),
        )
        .expect("symlink source package");
        symlink(
            worktree.path().join("rigs/b"),
            worktree.path().join("rigs/b-link"),
        )
        .expect("symlink sibling package");

        let error = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/a-link"),
            "rigs/b-link",
            &worktree.path().display().to_string(),
        )
        .expect_err("symlink to sibling is outside declared source directory");
        assert!(error.message.contains("outside the declared source root"));
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn relative_source_root_or_package_symlink_escaping_worktree_rejects() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().expect("worktree");
        let external = tempfile::tempdir().expect("external package");
        std::fs::create_dir_all(worktree.path().join("rigs")).expect("source root");
        symlink(external.path(), worktree.path().join("external-source"))
            .expect("external source symlink");
        symlink(
            external.path(),
            worktree.path().join("rigs/external-package"),
        )
        .expect("external package symlink");

        for (source_root, package, message) in [
            (
                "external-source",
                "external-source",
                "source root resolves outside the declared worktree",
            ),
            (
                "rigs",
                "rigs/external-package",
                "package path resolves outside the declared worktree",
            ),
        ] {
            let error = resolve_installed_rig_source(
                "fixture-matrix",
                Some(source_root),
                package,
                &worktree.path().display().to_string(),
            )
            .expect_err("symlink outside worktree rejects");
            assert!(error.message.contains(message), "{}", error.message);
        }
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn relative_internal_symlink_source_and_package_are_authorized() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().expect("worktree");
        let package = worktree.path().join("rigs/authorized");
        std::fs::create_dir_all(&package).expect("authorized package");
        symlink(&package, worktree.path().join("rigs/authorized-link"))
            .expect("internal package symlink");

        let resolved = resolve_installed_rig_source(
            "fixture-matrix",
            Some("rigs/authorized-link"),
            "rigs/authorized-link",
            &worktree.path().display().to_string(),
        )
        .expect("internal symlink remains inside the declared worktree");

        assert_eq!(
            resolved.package_path,
            package.canonicalize().unwrap().display().to_string()
        );
    }

    #[test]
    fn remote_package_path_rejects_paths_outside_snapshot() {
        let error = remote_package_path(
            "fixture-matrix",
            "/snapshot/worktree",
            "/outside/package",
            "/runner/worktree",
        )
        .expect_err("outside package cannot remap to snapshot root");

        assert!(error
            .message
            .contains("cannot be remapped from the synced worktree"));
        assert!(error.details["tried"]
            .as_array()
            .expect("actionable hints")
            .iter()
            .filter_map(|hint| hint.as_str())
            .any(|hint| hint.contains("Reinstall the rig")));
    }

    #[test]
    fn absolute_local_rig_source_keeps_existing_package_boundary() {
        let package = tempfile::tempdir().expect("package");
        let rig_file = package.path().join("rig.json");
        std::fs::write(&rig_file, "{}").expect("rig file");

        let resolved = resolve_installed_rig_source(
            "fixture-matrix",
            Some(&package.path().display().to_string()),
            &rig_file.display().to_string(),
            "",
        )
        .expect("absolute source preserves existing behavior");

        assert_eq!(
            resolved.snapshot_root,
            package.path().canonicalize().unwrap().display().to_string()
        );
        assert_eq!(resolved.package_path, resolved.source_root);
    }
}
