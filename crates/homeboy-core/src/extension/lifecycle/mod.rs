use homeboy_core::error::{Error, Result};
use homeboy_core::paths;
use homeboy_engine_primitives::identifier;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::extension::catalog::load_extension;

pub(crate) const EXTENSION_SOURCE_PREPARE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct InstallResult {
    pub extension_id: String,
    pub url: String,
    pub path: PathBuf,
    pub manifest_path: PathBuf,
    pub source_revision: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InstallForComponentResult {
    pub component_id: String,
    pub source: String,
    pub installed: Vec<InstallResult>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateResult {
    pub extension_id: String,
    pub url: String,
    pub path: PathBuf,
    pub linked: bool,
    pub source_path: Option<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub source_update: homeboy_extension_contract::update_output::ExtensionSourceUpdate,
    pub repaired_source_metadata:
        Option<homeboy_extension_contract::source_metadata_repair::SourceMetadataRepair>,
}

mod maintenance;
mod refresh;
mod repair;
mod source;
pub mod source_metadata;
mod sparse_clone;
#[cfg(test)]
mod sparse_clone_tests;

pub use install_sources::{
    checkout_pinned_extension_source, materialize_checked_out_extension,
    materialize_extension_input,
};
pub use maintenance::{update_all, update_all_for_release};
mod release_revision;
mod release_sweep;
#[cfg(test)]
mod release_sweep_tests;
pub use refresh::{refresh, refresh_with_setup, RefreshResult};
pub use release_revision::{
    installed_precedes_running_release, installed_revisions_preceding_release, is_object_id,
    is_product_extension_source,
};
pub use repair::{
    install_many_guarded, install_many_with_revision, relink, replace, replace_with_revision,
    BatchInstallEntry, ReplaceResult,
};
pub use source::{
    check_update_available, check_update_available_until, is_generated_extension_metadata_path,
    is_git_url, is_local_source, managed_snapshot_path, read_recorded_source_revision,
    read_source_cleanliness, read_source_cleanliness_at, read_source_revision,
    read_source_revision_at, read_source_url, recorded_local_source, ExtensionSourceCleanliness,
    UpdateAvailable,
};
use source::{read_source_metadata_value, source_metadata_dir};
pub use update::OPERATOR_PIN_PREFIX;

pub fn slugify_id(value: &str) -> Result<String> {
    identifier::slugify_id(value, "extension_id")
}

/// Derive a extension ID from a git URL.
pub fn derive_id_from_url(url: &str) -> Result<String> {
    let trimmed = url.trim_end_matches('/');
    let segment = trimmed
        .split('/')
        .next_back()
        .unwrap_or(trimmed)
        .trim_end_matches(".git");

    slugify_id(segment)
}

/// Returns the path to a extension's manifest file: {extension_dir}/{id}.json
fn manifest_path_for_extension(extension_dir: &Path, id: &str) -> PathBuf {
    extension_dir.join(format!("{}.json", id))
}

/// Install a extension from a git URL or link a local directory.
/// Automatically detects whether source is a URL (git clone) or local path (symlink).
pub fn install(source: &str, id_override: Option<&str>) -> Result<InstallResult> {
    install_with_revision(source, id_override, None)
}

/// Install a extension from a git URL or link a local directory.
/// Git URL installs optionally check out a branch, tag, or commit after cloning.
pub fn install_with_revision(
    source: &str,
    id_override: Option<&str>,
    revision: Option<&str>,
) -> Result<InstallResult> {
    if is_git_url(source) {
        install_from_url(source, id_override, revision, true)
    } else {
        install_from_path(source, id_override, revision, None, true)
    }
}

/// Install every extension declared by a component from the same source,
/// optionally at one git ref so every extension comes from the same release.
///
/// Already-installed extensions are skipped so CI setup can be re-run safely.
pub fn install_for_component(
    component: &homeboy_core::component::Component,
    source: &str,
    revision: Option<&str>,
) -> Result<InstallForComponentResult> {
    let extensions = component.extensions.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "component",
            format!("Component '{}' has no extensions configured", component.id),
            Some(component.id.clone()),
            None,
        )
    })?;

    if extensions.is_empty() {
        return Err(Error::validation_invalid_argument(
            "component",
            format!("Component '{}' has no extensions configured", component.id),
            Some(component.id.clone()),
            None,
        ));
    }

    let mut extension_ids: Vec<String> = extensions.keys().cloned().collect();
    extension_ids.sort();

    let mut installed = Vec::new();
    let mut skipped = Vec::new();

    for extension_id in extension_ids {
        if paths::extension(&extension_id)?.symlink_metadata().is_ok() {
            load_extension(&extension_id)?;
            skipped.push(extension_id);
            continue;
        }

        installed.push(install_with_revision(
            source,
            Some(&extension_id),
            revision,
        )?);
    }

    Ok(InstallForComponentResult {
        component_id: component.id.clone(),
        source: source.to_string(),
        installed,
        skipped,
    })
}

/// Converge declared extensions to the requested product release before a build.
/// An extension already provisioned by the caller at its explicit pin is
/// kept. Missing extensions and other installed pins converge to the release.
pub fn install_for_component_release(
    component: &homeboy_core::component::Component,
    source: &str,
    revision: &str,
    provisioned_ref: Option<&str>,
) -> Result<()> {
    let Some(extensions) = component.extensions.as_ref() else {
        return Ok(());
    };
    let mut ids: Vec<_> = extensions.keys().collect();
    ids.sort();
    for id in ids {
        let extension_dir = paths::extension(id)?;
        if extension_dir.symlink_metadata().is_err() {
            install_with_revision(source, Some(id), Some(revision))?;
        } else if update::read_source_requested_ref(&extension_dir)
            .as_deref()
            .is_some_and(|installed| installed == revision || Some(installed) == provisioned_ref)
        {
            load_extension(id)?;
        } else {
            refresh(source, Some(id), Some(revision))?;
        }
    }
    Ok(())
}

mod install_sources;
/// Resolves a declared shared asset beneath an explicit isolated Homeboy config root.
pub use install_sources::isolated_shared_asset_target;
/// Resolves declared shared assets to their current controller-side sources.
pub use install_sources::shared_assets_for_extension_source;
/// Returns the non-empty shared asset paths declared by an extension source root.
pub use install_sources::shared_assets_for_root;
use install_sources::{install_from_path, install_from_url};
pub(crate) use install_sources::{
    install_linked_shared_assets, rename_dir, resolve_cloned_extension,
};

mod update;
#[cfg(test)]
use update::is_extension_update_workdir_clean;
pub(crate) use update::write_requested_source_ref;
pub(crate) use update::write_source_metadata;
pub use update::{
    extension_update_dirty_paths, linked_extension_source_divergence, resolve_update_revisions,
    update, update_linked_group, LINKED_SOURCE_DIVERGENCE_PREFIX,
};

/// Uninstall a extension. Automatically detects symlinks vs cloned directories.
/// - Symlinked extensions: removes symlink only (source preserved)
/// - Cloned extensions: removes directory entirely
pub fn uninstall(extension_id: &str) -> Result<PathBuf> {
    let extension_dir = paths::extension(extension_id)?;
    let metadata = match std::fs::symlink_metadata(&extension_dir) {
        Ok(metadata) => metadata,
        Err(_) => {
            return Err(Error::extension_not_found(extension_id.to_string(), vec![]));
        }
    };

    if metadata.file_type().is_symlink() {
        // Symlinked extension: just remove the symlink, source directory is preserved
        std::fs::remove_file(&extension_dir)
            .map_err(|e| Error::internal_io(e.to_string(), Some("remove symlink".to_string())))?;
    } else {
        // Cloned extension: remove the directory
        std::fs::remove_dir_all(&extension_dir).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some("remove extension directory".to_string()),
            )
        })?;
    }

    Ok(extension_dir)
}

#[cfg(test)]
mod tests {
    use super::update_all;
    use super::{
        install, install_for_component, install_for_component_release, install_with_revision,
        is_extension_update_workdir_clean, load_extension, read_source_revision, read_source_url,
        refresh, register_component_install_runner, shared_assets_for_extension_source,
        source_metadata, uninstall, update,
    };
    use crate::test_support::write_shared_asset_manifest;

    use homeboy_core::component;
    use homeboy_core::test_support::{
        with_isolated_home, write_extension_fixture, write_extension_fixture_with_version,
    };
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tempfile::TempDir;

    fn write_extension_fixture_with_setup(root: &Path, id: &str) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).expect("extension dir");
        fs::write(
            dir.join(format!("{}.json", id)),
            format!(
                r#"{{"name":"{} extension","version":"1.0.0","executable":{{"runtime":{{"setup_command":"printf setup >> setup-count.txt"}}}}}}"#,
                id
            ),
        )
        .expect("extension manifest");
    }

    #[cfg(unix)]
    #[test]
    fn uninstalling_a_dangling_link_removes_only_its_registration() {
        with_isolated_home(|home| {
            let extensions_dir = home.path().join(".config/homeboy/extensions");
            let sibling = extensions_dir.join("other-runtime");
            let shared_asset = extensions_dir.join("shared-tools/tool.sh");
            fs::create_dir_all(&sibling).expect("sibling extension");
            fs::write(sibling.join("other-runtime.json"), "{}").expect("sibling manifest");
            fs::create_dir_all(shared_asset.parent().expect("shared asset parent"))
                .expect("shared asset directory");
            fs::write(&shared_asset, "shared").expect("shared asset");

            let stale = extensions_dir.join("swift");
            let removed_source = home.path().join("extension-sources/swift");
            std::os::unix::fs::symlink(&removed_source, &stale).expect("dangling link");

            let removed = uninstall("swift").expect("uninstall dangling extension");

            assert_eq!(removed, stale);
            assert!(fs::symlink_metadata(&stale).is_err());
            assert!(sibling.join("other-runtime.json").is_file());
            assert_eq!(fs::read_to_string(shared_asset).unwrap(), "shared");
            assert!(!removed_source.exists());
        });
    }

    fn write_component_fixture(root: &Path, extensions: &[&str]) {
        let extension_json = extensions
            .iter()
            .map(|id| format!(r#"    "{}": {{}}"#, id))
            .collect::<Vec<_>>()
            .join(",\n");

        fs::write(
            root.join("homeboy.json"),
            format!(
                r#"{{
  "id": "multi-extension-component",
  "extensions": {{
{}
  }}
}}"#,
                extension_json
            ),
        )
        .expect("component config");
    }

    fn write_declared_runtime_shared_assets(root: &Path) {
        write_shared_asset_manifest(
            root,
            &[
                "shared-tools",
                "shared-helpers",
                "shared-contracts",
                "dependency-adapters",
            ],
        );
        write_shared_runtime_fixture(root);
    }

    fn write_shared_runtime_fixture(root: &Path) {
        let runtime_script = root.join(
            "shared-tools/sample-runtime/scripts/agent/sample-runtime-agent-task-executor.cjs",
        );
        fs::create_dir_all(runtime_script.parent().expect("runtime script parent"))
            .expect("runtime script dir");
        fs::write(&runtime_script, "console.log('sample runtime');\n").expect("runtime script");

        let runtime_agent_ci_helper =
            root.join("shared-helpers/lib/agent-task-provider-contract.js");
        fs::create_dir_all(
            runtime_agent_ci_helper
                .parent()
                .expect("runtime agent ci helper parent"),
        )
        .expect("runtime agent ci helper dir");
        fs::write(
            &runtime_agent_ci_helper,
            "module.exports = { schema: 'fixture' };\n",
        )
        .expect("runtime agent ci helper");

        let agent_task_contract = root.join("shared-contracts/agent-task-provider-contract.js");
        fs::create_dir_all(
            agent_task_contract
                .parent()
                .expect("agent task contract parent"),
        )
        .expect("agent task contract dir");
        fs::write(
            &agent_task_contract,
            "module.exports = { contract: 'fixture' };\n",
        )
        .expect("agent task contract");

        let dependency_adapter = root.join("dependency-adapters/examples/nodejs.json");
        fs::create_dir_all(
            dependency_adapter
                .parent()
                .expect("dependency adapter parent"),
        )
        .expect("dependency adapter dir");
        fs::write(
            &dependency_adapter,
            r#"{"schema":"fixture","ecosystem":"nodejs"}"#,
        )
        .expect("dependency adapter manifest");
    }

    fn commit_all(dir: &Path, message: &str) -> bool {
        homeboy_test_support::git::GitFixture::new(dir).succeeds(&["add", "."])
            && homeboy_test_support::git::GitFixture::new(dir).succeeds(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                message,
            ])
    }

    /// Push one new commit to `remote` from a scratch clone.
    fn advance_remote(home: &Path, remote: &Path) {
        let clone = home.join("advance-clone");
        assert!(homeboy_test_support::git::GitFixture::new(home).succeeds(&[
            "clone",
            "--quiet",
            remote.to_str().unwrap(),
            clone.to_str().unwrap()
        ]));
        fs::write(clone.join("CHANGELOG"), "next").unwrap();
        assert!(commit_all(&clone, "advance"));
        assert!(homeboy_test_support::git::GitFixture::new(&clone)
            .succeeds(&["push", "--quiet", "origin", "HEAD"]));
    }

    fn prepare_git_extension_repo(repo: &Path, extension_id: &str) -> Option<TempDir> {
        write_extension_fixture(repo, extension_id);
        prepare_git_repo(repo)
    }

    fn prepare_git_extension_monorepo(repo: &Path, extension_ids: &[&str]) -> Option<TempDir> {
        for extension_id in extension_ids {
            write_extension_fixture_with_setup(repo, extension_id);
        }
        prepare_git_repo(repo)
    }

    fn prepare_git_repo(repo: &Path) -> Option<TempDir> {
        if !homeboy_test_support::git::GitFixture::new(repo).succeeds(&["init", "--quiet"])
            || !commit_all(repo, "init")
        {
            return None;
        }

        let remote_parent = TempDir::new().expect("remote parent");
        let remote_path = remote_parent.path().join("extension.git");
        let remote_path_str = remote_path.to_string_lossy().to_string();
        if !homeboy_test_support::git::GitFixture::new(repo).succeeds(&[
            "clone",
            "--bare",
            repo.to_str().unwrap(),
            &remote_path_str,
        ]) {
            return None;
        }
        if !homeboy_test_support::git::GitFixture::new(repo).succeeds(&[
            "remote",
            "add",
            "origin",
            &remote_path_str,
        ]) {
            return None;
        }
        if !homeboy_test_support::git::GitFixture::new(repo)
            .succeeds(&["fetch", "origin", "--quiet"])
        {
            return None;
        }
        let branch = if homeboy_test_support::git::GitFixture::new(repo).succeeds(&[
            "rev-parse",
            "--verify",
            "main",
        ]) {
            "main"
        } else {
            "master"
        };
        if !homeboy_test_support::git::GitFixture::new(repo).succeeds(&[
            "branch",
            "--set-upstream-to",
            &format!("origin/{branch}"),
            branch,
        ]) {
            return None;
        }

        Some(remote_parent)
    }

    // Extension updates no longer run a plain `git pull`: they fetch the
    // configured upstream ref explicitly, then `git merge --ff-only
    // FETCH_HEAD` (see `git::fetch_and_merge_upstream_ff_only`). Count the
    // `fetch` invocation, which is the once-per-root operation this test
    // verifies happens only one time for a linked monorepo.
    #[cfg(unix)]
    fn write_git_wrapper(bin_dir: &Path, pull_count_file: &Path) {
        fs::create_dir_all(bin_dir).expect("wrapper bin dir");
        let real_git = Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("locate git");
        let real_git = String::from_utf8_lossy(&real_git.stdout).trim().to_string();
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "fetch" ]; then
  printf x >> '{}'
fi
exec '{}' "$@"
"#,
            pull_count_file.display(),
            real_git
        );
        let wrapper = bin_dir.join("git");
        homeboy_test_support::write_executable(&wrapper, script, 0o755).expect("git wrapper");
    }

    #[test]
    fn test_install_for_component_installs_multiple_extensions() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture(&source, "alpha");
            write_extension_fixture(&source, "beta");

            let component_dir = home.join("component");
            fs::create_dir_all(&component_dir).expect("component dir");
            write_component_fixture(&component_dir, &["alpha", "beta"]);
            let component = component::discover_from_portable(&component_dir).expect("component");

            let result = install_for_component(&component, &source.to_string_lossy(), None)
                .expect("install should succeed");

            let installed_ids = result
                .installed
                .iter()
                .map(|entry| entry.extension_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(result.component_id, "multi-extension-component");
            assert_eq!(installed_ids, vec!["alpha", "beta"]);
            assert!(result.skipped.is_empty());
            assert!(home
                .join(".config/homeboy/extensions/alpha/alpha.json")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/beta/beta.json")
                .exists());
        });
    }

    #[test]
    fn component_release_install_converges_and_reuses_the_release_pin() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture(&source, "alpha");
            let dir = home.join("component");
            fs::create_dir_all(&dir).unwrap();
            write_component_fixture(&dir, &["alpha"]);
            let component = component::discover_from_portable(&dir).unwrap();
            let source = source.to_string_lossy();
            install_for_component_release(&component, &source, "v1", None).unwrap();
            install_for_component_release(&component, &source, "v2", Some("v1")).unwrap();
            let installed = home.join(".config/homeboy/extensions/alpha");
            assert_eq!(
                super::update::read_source_requested_ref(&installed).as_deref(),
                Some("v1")
            );
            fs::write(
                installed.join("alpha.json"),
                r#"{"name":"alpha","version":"1.0.0","requires":{"homeboy":">=999.0.0"}}"#,
            )
            .unwrap();
            let error = install_for_component(&component, &source, None)
                .expect_err("an existing incompatible install must report its requirement");
            assert!(error.message.contains("requires homeboy >=999.0.0"));

            let replacement = home.join("replacement");
            write_extension_fixture_with_version(&replacement, "alpha", "2.0.0");
            install_for_component_release(&component, &replacement.to_string_lossy(), "v2", None)
                .unwrap();
            let refreshed =
                load_extension("alpha").expect("release refresh replaced the incompatible tree");
            assert_eq!(refreshed.version, "2.0.0");
            assert_eq!(
                super::update::read_source_requested_ref(&installed).as_deref(),
                Some("v2")
            );
        });
    }

    #[test]
    fn component_setup_installs_configured_extensions_from_source() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture(&source, "alpha");
            write_extension_fixture(&source, "beta");

            let component_dir = home.join("component");
            fs::create_dir_all(&component_dir).expect("component dir");
            write_component_fixture(&component_dir, &["alpha", "beta"]);

            register_component_install_runner();
            let result = homeboy_core::setup::component_setup(
                None,
                Some(&component_dir.to_string_lossy()),
                &homeboy_core::setup::ComponentSetupOptions {
                    extension_source: Some(&source.to_string_lossy()),
                    skip_dependencies: true,
                },
            )
            .expect("setup should succeed");

            let extensions = result.extensions.expect("extensions installed");
            let installed_ids: Vec<&str> = extensions
                .installed
                .iter()
                .map(|entry| entry.extension_id.as_str())
                .collect();
            assert_eq!(installed_ids, vec!["alpha", "beta"]);
            assert!(result.dependencies.is_none(), "deps were skipped");
        });
    }

    #[test]
    fn test_install_for_component_skips_already_installed_extensions() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture(&source, "alpha");
            write_extension_fixture(&source, "beta");

            let component_dir = home.join("component");
            fs::create_dir_all(&component_dir).expect("component dir");
            write_component_fixture(&component_dir, &["alpha", "beta"]);
            let component = component::discover_from_portable(&component_dir).expect("component");

            install(&source.join("alpha").to_string_lossy(), Some("alpha"))
                .expect("pre-install alpha");

            let result = install_for_component(&component, &source.to_string_lossy(), None)
                .expect("install should succeed");

            let installed_ids = result
                .installed
                .iter()
                .map(|entry| entry.extension_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(installed_ids, vec!["beta"]);
            assert_eq!(result.skipped, vec!["alpha"]);
        });
    }

    #[test]
    fn refresh_installs_first_time_then_reinstalls_existing() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture_with_version(&source, "alpha", "1.0.0");

            let first = refresh(&source.join("alpha").to_string_lossy(), Some("alpha"), None)
                .expect("first-time refresh should install");
            assert_eq!(first.extension_id, "alpha");
            assert!(
                !first.uninstalled_previous,
                "first-time refresh has nothing to uninstall"
            );

            // Update the source, then refresh — the reinstall should pick it up
            // without erroring on the pre-existing install.
            write_extension_fixture_with_version(&source, "alpha", "2.0.0");
            let result = refresh(&source.join("alpha").to_string_lossy(), Some("alpha"), None)
                .expect("refresh over existing install should succeed");

            assert!(
                result.uninstalled_previous,
                "refresh should remove the prior install before reinstalling"
            );
            assert_eq!(
                load_extension("alpha").expect("reinstalled").version,
                "2.0.0"
            );
        });
    }

    #[test]
    fn refresh_preserves_existing_install_when_replacement_setup_fails() {
        with_isolated_home(|home| {
            let home = home.path();
            let old_source = home.join("old-source");
            let invalid_source = home.join("invalid-source");
            write_extension_fixture_with_version(&old_source, "wordpress", "1.0.0");
            fs::create_dir_all(invalid_source.join("wordpress")).expect("replacement source");
            fs::write(
                invalid_source.join("wordpress/wordpress.json"),
                r#"{"name":"wordpress extension","version":"2.0.0","executable":{"runtime":{"setup_command":"false"}}}"#,
            )
            .expect("failing replacement manifest");

            let first = refresh(&old_source.to_string_lossy(), Some("wordpress"), None)
                .expect("install previous snapshot");
            let previous_target = fs::read_link(&first.path).expect("snapshot link");

            let err = refresh(&invalid_source.to_string_lossy(), Some("wordpress"), None)
                .expect_err("refresh should reject the invalid replacement");

            assert!(!err.message.is_empty());
            let installed_path = home.join(".config/homeboy/extensions/wordpress");
            assert_eq!(
                fs::read_link(&installed_path).expect("preserved extension link"),
                previous_target
            );
            assert_eq!(
                read_source_url(&installed_path).as_deref(),
                Some(first.url.as_str())
            );
            assert_eq!(
                load_extension("wordpress")
                    .expect("preserved extension")
                    .version,
                "1.0.0"
            );
            assert!(
                !home
                    .join(".config/homeboy/extensions/.replace-link-tmp-wordpress")
                    .exists(),
                "failed refresh should not leave a replacement link"
            );
        });
    }

    #[test]
    fn refresh_from_transient_local_source_installs_durable_target() {
        with_isolated_home(|home| {
            let home = home.path();
            let lab_source = home.join("Developer/_lab_workspaces/run-123");
            write_extension_fixture(&lab_source, "alpha");
            write_declared_runtime_shared_assets(&lab_source);

            let result = refresh(
                &lab_source.join("alpha").to_string_lossy(),
                Some("alpha"),
                None,
            )
            .expect("refresh should install from transient source");

            fs::remove_dir_all(&lab_source).expect("simulate Lab workspace cleanup");

            let extension = load_extension("alpha").expect("extension should survive cleanup");
            assert_eq!(extension.id, "alpha");
            assert!(
                result.path.exists(),
                "installed extension target should not dangle after source cleanup"
            );

            let linked_target = fs::read_link(&result.path).expect("refresh install link target");
            assert!(linked_target.ends_with(".config/homeboy/extension-sources/alpha/alpha"));
            assert!(linked_target.exists());
            assert!(home
                .join(".config/homeboy/extensions/dependency-adapters/examples/nodejs.json")
                .exists());
        });
    }

    #[test]
    fn refresh_local_git_source_reports_current_revision_over_copied_marker() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let _remote = match prepare_git_extension_repo(&source, "nodejs") {
                Some(remote) => remote,
                None => return,
            };
            let source_revision = homeboy_test_support::git::GitFixture::new(&source)
                .optional_output(&["rev-parse", "HEAD"])
                .expect("source revision");
            fs::write(source.join("nodejs/.source-revision"), "stale-marker\n")
                .expect("stale copied marker");

            let result = refresh(
                &source.join("nodejs").to_string_lossy(),
                Some("nodejs"),
                None,
            )
            .expect("refresh should install from local git source");

            assert_eq!(
                result.source_revision.as_deref(),
                Some(source_revision.as_str())
            );
            assert_eq!(
                read_source_revision("nodejs").as_deref(),
                Some(source_revision.as_str())
            );
            assert_eq!(
                fs::read_to_string(result.path.join(".source-revision"))
                    .expect("copied source marker")
                    .trim(),
                "stale-marker",
                "fixture keeps the copied stale marker that used to win reporting"
            );
        });
    }

    #[test]
    fn install_without_replace_remains_non_destructive() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source");
            write_extension_fixture(&source, "swift");

            install(&source.join("swift").to_string_lossy(), Some("swift"))
                .expect("initial install");

            let err = install(&source.join("swift").to_string_lossy(), Some("swift"))
                .expect_err("second install should still fail");

            assert!(err.to_string().contains("already exists"));
        });
    }

    #[test]
    fn linked_update_does_not_write_source_revision_to_source_checkout() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let _remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };

            let extension_source = source.join("wordpress");
            install(&extension_source.to_string_lossy(), Some("wordpress"))
                .expect("install linked extension");

            let before = read_source_revision("wordpress").expect("linked git revision");
            assert!(!extension_source.join(".source-revision").exists());

            update("wordpress", false, None).expect("update linked extension");

            assert!(
                !extension_source.join(".source-revision").exists(),
                "linked update must not write metadata into the source checkout"
            );
            assert_eq!(
                read_source_revision("wordpress"),
                Some(before),
                "linked extensions should resolve revisions through git discovery"
            );
        });
    }

    #[test]
    fn linked_install_with_explicit_revision_writes_sidecar_source_metadata() {
        with_isolated_home(|home| {
            let home_path = home.path();
            let source = home_path.join("staged-source");
            fs::create_dir_all(&source).expect("source repo");
            let _remote =
                prepare_git_extension_repo(&source, "wordpress").expect("prepare local git source");
            let revision = homeboy_test_support::git::GitFixture::new(&source)
                .optional_output(&["rev-parse", "HEAD"])
                .expect("full source revision");

            let result = install_with_revision(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
                Some("HEAD"),
            )
            .expect("install linked staged extension");

            assert!(result.path.is_symlink());
            assert!(
                !source.join("wordpress/.source-revision").exists(),
                "linked install metadata should not dirty the source checkout"
            );
            assert_eq!(
                read_source_revision("wordpress").as_deref(),
                Some(revision.as_str())
            );
            assert_eq!(
                fs::read_to_string(
                    home_path.join(".config/homeboy/extensions/.wordpress.source-revision")
                )
                .expect("recorded sidecar revision"),
                revision
            );
            assert_eq!(
                super::update::read_source_requested_ref(&result.path).as_deref(),
                Some("HEAD")
            );
            assert_eq!(
                read_source_url(&result.path).as_deref(),
                Some(source.join("wordpress").to_string_lossy().as_ref())
            );

            let resolved = source_metadata::resolve_source_url("wordpress")
                .expect("source url resolves from linked sidecar");
            assert_eq!(
                resolved.url,
                source.join("wordpress").to_string_lossy().to_string()
            );
        });
    }

    #[test]
    fn extension_update_dirty_gate_ignores_generated_metadata_but_blocks_user_files() {
        let temp = TempDir::new().expect("create tempdir");
        let repo = temp.path();
        let extension_dir = repo.join("wordpress");
        write_extension_fixture(repo, "wordpress");
        if !homeboy_test_support::git::GitFixture::new(repo).succeeds(&["init", "--quiet"])
            || !commit_all(repo, "init")
        {
            return;
        }

        fs::write(
            extension_dir.join(".source-url"),
            "https://example.com/ext.git",
        )
        .expect("source url metadata");
        fs::write(extension_dir.join(".source-revision"), "abc123")
            .expect("source revision metadata");
        assert!(
            is_extension_update_workdir_clean(repo, &extension_dir).is_ok(),
            "generated extension metadata should not block update"
        );

        fs::write(extension_dir.join("notes.txt"), "user work").expect("user-authored dirty file");

        let dirty_paths = is_extension_update_workdir_clean(repo, &extension_dir)
            .expect_err("user-authored dirt should still block update");
        assert!(
            dirty_paths.iter().any(|path| path == "wordpress/notes.txt"),
            "the gate must name the offending paths, got {:?}",
            dirty_paths
        );
    }

    #[test]
    fn cloned_monorepo_install_preserves_source_revision_marker() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            let result = install(&remote_url.to_string_lossy(), Some("wordpress"))
                .expect("install cloned extension");

            assert!(result.path.join(".source-revision").exists());
            assert_eq!(
                fs::read_to_string(result.path.join(".source-url"))
                    .expect("source url marker")
                    .trim(),
                remote_url.to_string_lossy()
            );
            assert_eq!(
                read_source_revision("wordpress"),
                result.source_revision,
                "monorepo installs keep the stored source revision after .git is discarded"
            );
        });
    }

    #[test]
    fn cloned_monorepo_install_materializes_declared_shared_scripts() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "rust");
            write_shared_asset_manifest(&source, &["scripts/lib"]);
            let shared_helper = source.join("scripts/lib/test-result-adapters.sh");
            fs::create_dir_all(shared_helper.parent().expect("helper parent"))
                .expect("shared scripts dir");
            fs::write(
                &shared_helper,
                "homeboy_parse_test_results_with_adapters() { :; }\n",
            )
            .expect("shared helper");
            let remote = match prepare_git_repo(&source) {
                Some(remote) => remote,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            let installed = install(&remote_url.to_string_lossy(), Some("rust"))
                .expect("install cloned extension");

            assert!(home
                .join(".config/homeboy/extensions/rust/rust.json")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/scripts/lib/test-result-adapters.sh")
                .exists());
            assert!(installed.path.join(".homeboy-extension-root.json").exists());
            assert_eq!(
                shared_assets_for_extension_source(&installed.path).unwrap(),
                vec![(
                    "scripts/lib".to_string(),
                    home.join(".config/homeboy/extensions/scripts/lib")
                )],
                "cloned installs retain enough declaration metadata for Lab to resolve the installed shared asset"
            );
        });
    }

    #[test]
    fn declared_external_installation_shared_sources_and_writes_ignore_different_ambient_config() {
        with_isolated_home(|home| {
            let ambient = home.path().join("ambient-config");
            let _config =
                homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_CONFIG_ROOT", &ambient);
            let _data = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_DATA_DIR",
                home.path().join("data"),
            );
            let _runtime = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_RUNTIME_TMPDIR",
                home.path().join("runtime"),
            );
            let source = home.path().join("source-repo");
            write_extension_fixture(&source, "rust");
            write_shared_runtime_fixture(&source);
            let shared = [
                "shared-tools",
                "shared-helpers",
                "shared-contracts",
                "scripts/lib",
            ];
            write_shared_asset_manifest(&source, &shared);
            fs::create_dir_all(source.join("scripts/lib")).unwrap();
            fs::write(source.join("scripts/lib/helper.sh"), "declared helper\n").unwrap();
            let external = home.path().join("external-installation/config");
            let extension = external.join("extensions/rust");
            fs::create_dir_all(extension.parent().unwrap()).unwrap();
            for path in shared {
                let target = ambient.join("extensions").join(path);
                fs::create_dir_all(&target).unwrap();
                fs::write(target.join("ambient-sentinel"), "ambient unchanged").unwrap();
            }
            super::resolve_cloned_extension(&source, "rust", &extension, "fixture-source").unwrap();
            let actual = shared_assets_for_extension_source(&extension).unwrap();
            assert_eq!(actual.len(), shared.len());
            for path in shared {
                let target = external.join("extensions").join(path);
                assert!(actual.contains(&(path.to_string(), target.clone())));
                assert!(target.is_dir());
                let ambient_target = ambient.join("extensions").join(path);
                assert_eq!(
                    fs::read_to_string(ambient_target.join("ambient-sentinel")).unwrap(),
                    "ambient unchanged"
                );
                assert_eq!(
                    fs::read_dir(ambient_target).unwrap().count(),
                    1,
                    "install must not write selected assets into the ambient registry"
                );
            }
            assert_eq!(
                fs::read_to_string(
                    external.join("extensions/shared-contracts/agent-task-provider-contract.js")
                )
                .unwrap(),
                fs::read_to_string(source.join("shared-contracts/agent-task-provider-contract.js"))
                    .unwrap()
            );
            assert_eq!(
                fs::read_to_string(
                    external.join("extensions/shared-helpers/lib/agent-task-provider-contract.js")
                )
                .unwrap(),
                fs::read_to_string(
                    source.join("shared-helpers/lib/agent-task-provider-contract.js")
                )
                .unwrap()
            );
            assert!(external.join("extensions/shared-tools/sample-runtime/scripts/agent/sample-runtime-agent-task-executor.cjs").is_file());
            assert_eq!(
                fs::read_to_string(external.join("extensions/scripts/lib/helper.sh")).unwrap(),
                "declared helper\n"
            );

            // A gate's private store links the extension and the host's shared
            // directories: reading goes through the links, writing does not.
            #[cfg(unix)]
            {
                let gate = home.path().join("gate/extensions");
                fs::create_dir_all(&gate).unwrap();
                for name in ["rust", "scripts"] {
                    std::os::unix::fs::symlink(
                        external.join("extensions").join(name),
                        gate.join(name),
                    )
                    .unwrap();
                }
                let linked = shared_assets_for_extension_source(&gate.join("rust")).unwrap();
                assert!(linked.contains(&("scripts/lib".into(), gate.join("scripts/lib"))));
                write_extension_fixture(&source, "rust");
                let error = super::resolve_cloned_extension(
                    &source,
                    "rust",
                    &gate.join("second"),
                    "fixture-source",
                )
                .unwrap_err();
                assert!(error.message.contains("symlink"), "{error}");
                assert_eq!(
                    fs::read_to_string(external.join("extensions/scripts/lib/helper.sh")).unwrap(),
                    "declared helper\n"
                );
            }
        });
    }

    #[test]
    fn cloned_monorepo_install_materializes_declared_shared_assets() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "wordpress");
            write_declared_runtime_shared_assets(&source);
            let remote = match prepare_git_repo(&source) {
                Some(remote) => remote,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            install(&remote_url.to_string_lossy(), Some("wordpress"))
                .expect("install cloned extension");

            assert!(home
                .join(".config/homeboy/extensions/wordpress/wordpress.json")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/shared-tools/sample-runtime/scripts/agent/sample-runtime-agent-task-executor.cjs")
                .exists());
            assert!(home
                .join(
                    ".config/homeboy/extensions/shared-helpers/lib/agent-task-provider-contract.js"
                )
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/shared-contracts/agent-task-provider-contract.js")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/dependency-adapters/examples/nodejs.json")
                .exists());

            // Cloned installs must copy: the clone temp dir is discarded, so the
            // shared trees have to be standalone directories, not symlinks.
            let runtimes = home.join(".config/homeboy/extensions/shared-tools");
            let meta = fs::symlink_metadata(&runtimes).expect("shared-tools exists");
            assert!(
                meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                "cloned install should copy shared-tools as a real directory"
            );
        });
    }

    #[test]
    fn extracted_monorepo_update_materializes_declared_shared_assets() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            install(&remote_url.to_string_lossy(), Some("wordpress"))
                .expect("install cloned extension");

            write_declared_runtime_shared_assets(&source);
            assert!(commit_all(&source, "add runtime package"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));

            update("wordpress", false, None).expect("update cloned extension");

            assert!(home
                .join(".config/homeboy/extensions/shared-tools/sample-runtime/scripts/agent/sample-runtime-agent-task-executor.cjs")
                .exists());
            assert!(home
                .join(
                    ".config/homeboy/extensions/shared-helpers/lib/agent-task-provider-contract.js"
                )
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/shared-contracts/agent-task-provider-contract.js")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/dependency-adapters/examples/nodejs.json")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/wordpress/.homeboy-extension-root.json")
                .exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn linked_install_symlinks_shared_trees_instead_of_copying() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "wordpress");
            write_shared_runtime_fixture(&source);
            let shared_helper = source.join("scripts/lib/test-result-adapters.sh");
            write_shared_asset_manifest(
                &source,
                &[
                    "shared-tools",
                    "shared-helpers",
                    "shared-contracts",
                    "dependency-adapters",
                    "scripts/lib",
                ],
            );
            fs::create_dir_all(shared_helper.parent().expect("helper parent"))
                .expect("shared scripts dir");
            fs::write(&shared_helper, "noop() { :; }\n").expect("shared helper");

            install(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
            )
            .expect("install linked extension");

            // Each shared tree must be a symlink pointing back at the live source,
            // not a standalone copy, so local edits go live without a reinstall.
            for (target, link_source) in [
                (
                    home.join(".config/homeboy/extensions/shared-tools"),
                    source.join("shared-tools"),
                ),
                (
                    home.join(".config/homeboy/extensions/shared-helpers"),
                    source.join("shared-helpers"),
                ),
                (
                    home.join(".config/homeboy/extensions/shared-contracts"),
                    source.join("shared-contracts"),
                ),
                (
                    home.join(".config/homeboy/extensions/scripts/lib"),
                    source.join("scripts/lib"),
                ),
                (
                    home.join(".config/homeboy/extensions/dependency-adapters"),
                    source.join("dependency-adapters"),
                ),
            ] {
                let meta = fs::symlink_metadata(&target)
                    .unwrap_or_else(|_| panic!("shared target exists: {}", target.display()));
                assert!(
                    meta.file_type().is_symlink(),
                    "{} should be a symlink for a linked install",
                    target.display()
                );
                assert_eq!(
                    fs::canonicalize(&target).expect("resolve symlink target"),
                    fs::canonicalize(&link_source).expect("resolve link source"),
                    "{} should resolve to the live source tree",
                    target.display()
                );
            }

            // A source edit after install is visible without a reinstall.
            fs::write(
                source.join("shared-contracts/agent-task-provider-contract.js"),
                "module.exports = { contract: 'edited-live' };\n",
            )
            .expect("edit shared source file");
            let observed = fs::read_to_string(home.join(
                ".config/homeboy/extensions/shared-contracts/agent-task-provider-contract.js",
            ))
            .expect("read installed contract");
            assert!(observed.contains("edited-live"), "{observed}");
        });
    }

    #[test]
    fn linked_monorepo_root_install_with_id_materializes_declared_shared_assets() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "wordpress");
            write_declared_runtime_shared_assets(&source);

            install(&source.to_string_lossy(), Some("wordpress"))
                .expect("install linked extension from monorepo root");

            assert!(home
                .join(".config/homeboy/extensions/wordpress/wordpress.json")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/shared-tools/sample-runtime/scripts/agent/sample-runtime-agent-task-executor.cjs")
                .exists());
            assert!(home
                .join(".config/homeboy/extensions/shared-contracts/agent-task-provider-contract.js")
                .exists());
        });
    }

    #[test]
    fn linked_install_reports_manifest_path() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "wordpress");

            let result = install(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
            )
            .expect("install linked extension");

            assert_eq!(
                result.manifest_path,
                home.join(".config/homeboy/extensions/wordpress/wordpress.json")
            );
        });
    }

    #[test]
    fn install_fails_when_setup_fails_and_removes_unready_extension() {
        with_isolated_home(|home| {
            let source = home.path().join("source-repo");
            let extension_dir = source.join("wordpress");
            fs::create_dir_all(&extension_dir).expect("extension dir");
            fs::write(
                extension_dir.join("wordpress.json"),
                r#"{"name":"wordpress","version":"1.0.0","executable":{"runtime":{"setup_command":"exit 23"}}}"#,
            )
            .expect("extension manifest");

            let _err = install(&extension_dir.to_string_lossy(), Some("wordpress"))
                .expect_err("failed setup must fail installation");

            assert!(
                std::fs::symlink_metadata(home.path().join(".config/homeboy/extensions/wordpress"))
                    .is_err(),
                "failed setup must not leave an installed-but-unready extension"
            );
        });
    }

    #[test]
    fn cloned_install_can_checkout_requested_branch() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "checkout",
                    "-b",
                    "next-extension"
                ])
            );
            write_extension_fixture_with_version(&source, "wordpress", "2.0.0");
            assert!(commit_all(&source, "branch extension update"));
            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "push",
                    "origin",
                    "next-extension"
                ])
            );
            let branch_revision = match homeboy_test_support::git::GitFixture::new(&source)
                .optional_output(&["rev-parse", "HEAD"])
            {
                Some(revision) => revision,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            let result = install_with_revision(
                &remote_url.to_string_lossy(),
                Some("wordpress"),
                Some("next-extension"),
            )
            .expect("install branch revision");

            let installed = load_extension("wordpress").expect("installed extension");
            assert_eq!(installed.version, "2.0.0");
            assert_eq!(
                result.source_revision.as_deref(),
                Some(branch_revision.as_str())
            );
            assert_eq!(
                fs::read_to_string(result.path.join(".source-revision"))
                    .expect("recorded source revision"),
                branch_revision
            );
        });
    }

    #[test]
    fn extracted_install_and_update_honor_requested_commit_pin() {
        with_isolated_home(|home| {
            let source = home.path().join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            let pinned_revision = match homeboy_test_support::git::GitFixture::new(&source)
                .optional_output(&["rev-parse", "HEAD"])
            {
                Some(revision) => revision,
                None => return,
            };
            write_extension_fixture_with_version(&source, "wordpress", "2.0.0");
            assert!(commit_all(&source, "default branch update"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));
            let remote_url = remote.path().join("extension.git");

            let result = install_with_revision(
                &remote_url.to_string_lossy(),
                Some("wordpress"),
                Some(&pinned_revision),
            )
            .expect("install pinned extracted extension");
            assert_eq!(load_extension("wordpress").unwrap().version, "1.0.0");
            assert_eq!(
                result.source_revision.as_deref(),
                Some(pinned_revision.as_str())
            );
            assert_eq!(
                read_source_revision("wordpress").as_deref(),
                Some(pinned_revision.as_str())
            );

            update("wordpress", false, None).expect("update pinned extracted extension");

            assert_eq!(load_extension("wordpress").unwrap().version, "1.0.0");
            assert_eq!(
                fs::read_to_string(
                    home.path()
                        .join(".config/homeboy/extensions/wordpress/.source-requested-ref"),
                )
                .unwrap()
                .trim(),
                pinned_revision
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn update_all_refreshes_independent_linked_roots_concurrently() {
        with_isolated_home(|home| {
            let mut remotes = Vec::new();
            let mut revisions = Vec::new();
            for id in ["fixture-a", "fixture-b"] {
                let source = home.path().join(id);
                fs::create_dir_all(&source).unwrap();
                let remote = prepare_git_extension_repo(&source, id).expect("git fixture");
                install(&source.join(id).to_string_lossy(), Some(id)).unwrap();
                let old = homeboy_test_support::git::GitFixture::new(&source)
                    .optional_output(&["rev-parse", "HEAD"])
                    .unwrap();
                advance_remote(&source, &remote.path().join("extension.git"));
                // The scratch clone is not part of the source worktree.
                fs::remove_dir_all(source.join("advance-clone")).unwrap();
                let probe = home.path().join(format!("{id}-upload-pack"));
                homeboy_test_support::write_executable(
                    &probe,
                    // Discovery and fetch open separate sessions. Delay only
                    // discovery so each root has one second of network latency.
                    format!(
                        "#!/bin/sh\nif [ ! -e '{marker}' ]; then\n  touch '{marker}'\n  echo start >> '{log}'\n  sleep 1\n  echo end >> '{log}'\nfi\nexec git-upload-pack \"$@\"\n",
                        marker = home.path().join(format!("{id}-probed")).display(),
                        log = home.path().join("discovery-sessions").display(),
                    ),
                    0o755,
                )
                .unwrap();
                assert!(
                    homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                        "config",
                        "remote.origin.uploadpack",
                        probe.to_str().unwrap()
                    ])
                );
                revisions.push((source, old));
                remotes.push(remote);
            }

            let mut progress_ids = Vec::new();
            let result = update_all(false, |id, index, total| {
                progress_ids.push(id.to_string());
                assert_eq!(index, progress_ids.len());
                assert_eq!(total, 2);
                Ok(())
            })
            .unwrap();
            // Both roots' slow discovery sessions overlap: serial refreshes
            // would log start/end/start/end.
            assert_eq!(
                fs::read_to_string(home.path().join("discovery-sessions")).unwrap(),
                "start\nstart\nend\nend\n",
                "independent linked roots must refresh concurrently"
            );
            assert!(result.skipped.is_empty(), "{:?}", result.skipped_details);
            assert_eq!(progress_ids, ["fixture-a", "fixture-b"]);
            assert_eq!(result.updated.len(), 2);
            for (index, (entry, (source, old))) in result.updated.iter().zip(revisions).enumerate()
            {
                assert_eq!(entry.extension_id, progress_ids[index]);
                let new = homeboy_test_support::git::GitFixture::new(&source)
                    .optional_output(&["rev-parse", "HEAD"])
                    .unwrap();
                assert_ne!(old, new);
                assert!(
                    old.starts_with(entry.source_update.old_source_revision.as_deref().unwrap())
                );
                assert!(
                    new.starts_with(entry.source_update.new_source_revision.as_deref().unwrap())
                );
            }
        });
    }

    #[test]
    fn linked_update_reports_reinstall_repair_when_source_is_not_git_backed() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("copied-source");
            fs::create_dir_all(&source).expect("source repo");
            write_extension_fixture(&source, "wordpress");

            install(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
            )
            .expect("install linked extension");

            let error = update("wordpress", false, None)
                .expect_err("non-git linked source should fail with repair guidance");

            assert!(
                error.message.contains("not inside a git checkout"),
                "unexpected error: {}",
                error.message
            );
            assert!(
                error.hints.iter().any(|hint| hint.message.contains(
                    "homeboy extension install <source-path-or-url> --id wordpress --reinstall"
                )),
                "expected reinstall repair hint, got: {:?}",
                error.hints
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_run_setup_if_configured() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_monorepo(&source, &["fixture-a", "fixture-b"])
            {
                Some(remote) => remote,
                None => return,
            };

            install(
                &source.join("fixture-a").to_string_lossy(),
                Some("fixture-a"),
            )
            .expect("install linked fixture-a extension");
            install(
                &source.join("fixture-b").to_string_lossy(),
                Some("fixture-b"),
            )
            .expect("install linked fixture-b extension");
            // Install now runs setup, so restore the fixture checkout to the
            // clean state required by this update-path test.
            fs::remove_file(source.join("fixture-a/setup-count.txt")).expect("clear setup output");
            fs::remove_file(source.join("fixture-b/setup-count.txt")).expect("clear setup output");
            advance_remote(home, &remote.path().join("extension.git"));

            let bin_dir = home.join("bin");
            let pull_count_file = home.join("pull-count");
            write_git_wrapper(&bin_dir, &pull_count_file);
            let old_path = std::env::var("PATH").unwrap_or_default();
            std::env::set_var("PATH", format!("{}:{}", bin_dir.display(), old_path));

            let result = update_all(false, |_, _, _| Ok(())).unwrap();

            std::env::set_var("PATH", old_path);

            let updated_ids = result
                .updated
                .iter()
                .map(|entry| entry.extension_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(updated_ids, vec!["fixture-a", "fixture-b"]);
            assert!(result.skipped.is_empty());
            assert_eq!(
                fs::read_to_string(&pull_count_file)
                    .unwrap_or_default()
                    .len(),
                1,
                "linked extensions sharing one git root should run one git pull"
            );
            assert_eq!(
                fs::read_to_string(source.join("fixture-a/setup-count.txt"))
                    .unwrap_or_default()
                    .matches("setup")
                    .count(),
                1,
                "fixture-a setup should still run after the shared root update"
            );
            assert_eq!(
                fs::read_to_string(source.join("fixture-b/setup-count.txt"))
                    .unwrap_or_default()
                    .matches("setup")
                    .count(),
                1,
                "fixture-b setup should still run after the shared root update"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_linked_source_skips_setup() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let _remote = match prepare_git_extension_monorepo(&source, &["fixture-a", "fixture-b"])
            {
                Some(remote) => remote,
                None => return,
            };
            for id in ["fixture-a", "fixture-b"] {
                install(&source.join(id).to_string_lossy(), Some(id))
                    .expect("install linked extension");
                fs::remove_file(source.join(id).join("setup-count.txt")).expect("clear setup");
            }

            update("fixture-a", false, None).expect("single linked update");
            let result = update_all(false, |_, _, _| Ok(())).unwrap();
            assert_eq!(result.updated.len(), 2, "{:?}", result.skipped_details);
            for id in ["fixture-a", "fixture-b"] {
                assert!(
                    !source.join(id).join("setup-count.txt").exists(),
                    "{id}: an unchanged linked source must not rerun setup"
                );
            }
            update("fixture-a", true, None).expect("forced linked update");
            assert!(
                source.join("fixture-a/setup-count.txt").exists(),
                "--force still reruns setup"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn linked_source_divergence_blocks_updates_but_force_pulls() {
        with_isolated_home(|home| {
            let source = home.path().join("source");
            fs::create_dir_all(&source).unwrap();
            let remote = prepare_git_extension_repo(&source, "fixture").expect("git fixture");
            let manifest_path = source.join("fixture/fixture.json");
            let mut manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            manifest["source_url"] = serde_json::json!("https://example.com/current");
            fs::write(&manifest_path, manifest.to_string()).unwrap();
            assert!(commit_all(&source, "declare source"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));
            install(&source.join("fixture").to_string_lossy(), Some("fixture")).unwrap();
            let before = homeboy_core::git::head_sha(&source);
            let error = update("fixture", false, None).unwrap_err();
            assert!(error
                .attributed_message()
                .contains("https://example.com/current"));
            assert!(error
                .attributed_message()
                .contains(&source.display().to_string()));
            let result = update_all(false, |_, _, _| Ok(())).unwrap();
            assert!(result.updated.is_empty());
            assert_eq!(
                result.skipped_details[0].hints,
                vec![
                    "homeboy extension install https://example.com/current --id fixture --replace",
                    "homeboy extension relink fixture <path to a checkout of the declared source>",
                ]
            );
            assert_eq!(homeboy_core::git::head_sha(&source), before);

            // Advance the remote without advancing the linked checkout.
            let remote_path = remote.path().join("extension.git");
            let writer = home.path().join("writer");
            assert!(
                homeboy_test_support::git::GitFixture::new(home.path()).succeeds(&[
                    "clone",
                    remote_path.to_str().unwrap(),
                    writer.to_str().unwrap()
                ])
            );
            fs::write(writer.join("new-file"), "new revision").unwrap();
            assert!(commit_all(&writer, "advance"));
            assert!(homeboy_test_support::git::GitFixture::new(&writer)
                .succeeds(&["push", "origin", "HEAD"]));
            update("fixture", true, None).expect("force pulls divergent origin");
            assert_ne!(homeboy_core::git::head_sha(&source), before);
            assert!(source.join("new-file").exists());

            // Local repository spelling differences use the same identity gate.
            manifest["source_url"] =
                serde_json::json!(format!("{}/", remote.path().join("extension").display()));
            fs::write(&manifest_path, manifest.to_string()).unwrap();
            assert!(commit_all(&source, "matching source spelling"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));
            assert!(super::linked_extension_source_divergence("fixture").is_none());
            update("fixture", false, None).expect("matching spelling updates");
            assert_eq!(
                update_all(false, |_, _, _| Ok(())).unwrap().updated.len(),
                1
            );
        });
    }

    #[test]
    fn linked_update_switches_clean_worktree_to_default_branch_or_detached_default() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let _remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            let default_branch = if homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                "rev-parse",
                "--verify",
                "main",
            ]) {
                "main"
            } else {
                "master"
            };

            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "checkout",
                    "-b",
                    "feature-linked-extension"
                ])
            );
            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "push",
                    "--set-upstream",
                    "origin",
                    "feature-linked-extension"
                ])
            );
            let stable_checkout = home.join("stable-checkout");
            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "worktree",
                    "add",
                    "--quiet",
                    stable_checkout.to_str().expect("stable checkout path"),
                    default_branch,
                ])
            );

            install(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
            )
            .expect("install linked extension");

            let result =
                update("wordpress", false, None).expect("linked update should use default branch");
            assert!(result.linked);
            assert_eq!(
                result.source_update.old_branch.as_deref(),
                Some("feature-linked-extension")
            );

            let branch_output = homeboy_test_support::git::GitFixture::new(&source)
                .try_execute(&["branch", "--show-current"])
                .expect("current branch");
            let current_branch = String::from_utf8_lossy(&branch_output.stdout)
                .trim()
                .to_string();
            assert_eq!(
                current_branch,
                result.source_update.new_branch.unwrap_or_default(),
                "linked update metadata should report the resulting branch"
            );
            assert!(
                current_branch == default_branch || current_branch.is_empty(),
                "linked update should use the default branch, or detached origin/default when the branch is checked out in another worktree"
            );
        });
    }

    #[test]
    fn unchanged_extracted_source_skips_clone_restage_and_setup() {
        with_isolated_home(|home| {
            let source = home.path().join("source-repo");
            fs::create_dir_all(&source).unwrap();
            let remote = prepare_git_extension_repo(&source, "wordpress").expect("git fixture");
            write_extension_fixture_with_setup(&source, "wordpress");
            assert!(commit_all(&source, "configure setup"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));
            let remote_url = remote.path().join("extension.git");
            let installed = install(&remote_url.to_string_lossy(), Some("wordpress")).unwrap();
            fs::write(installed.path.join("setup-count.txt"), "unchanged").unwrap();
            fs::write(installed.path.join("local-marker"), "keep").unwrap();
            // Any attempt to enter the clone/staging path fails on this file.
            let obstruction = installed
                .path
                .parent()
                .unwrap()
                .join(".update-clone-tmp-wordpress");
            fs::write(&obstruction, "must not touch").unwrap();
            let result = update("wordpress", false, None).expect("unchanged source skips clone");
            assert_eq!(
                result.source_update.old_source_revision,
                result.source_update.new_source_revision
            );
            assert!(result
                .source_update
                .update_note
                .unwrap()
                .contains("up to date"));
            assert_eq!(
                fs::read_to_string(installed.path.join("setup-count.txt")).unwrap(),
                "unchanged"
            );
            assert!(installed.path.join("local-marker").exists());
            assert!(
                update("wordpress", true, None).is_err(),
                "force enters refresh path"
            );
            fs::remove_file(obstruction).unwrap();
            update("wordpress", true, None).expect("forced refresh");
            assert_eq!(
                fs::read_to_string(installed.path.join("setup-count.txt")).unwrap(),
                "setup"
            );
            fs::write(source.join("wordpress/changed"), "new revision").unwrap();
            assert!(commit_all(&source, "changed source"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));
            update("wordpress", false, None).expect("changed source refreshes");
            assert!(installed.path.join("changed").exists());
            assert_eq!(
                fs::read_to_string(installed.path.join("setup-count.txt")).unwrap(),
                "setup"
            );
        });
    }

    #[test]
    fn conflicting_source_cannot_clobber_shared_runtime_assets() {
        with_isolated_home(|home| {
            let mut remotes = Vec::new();
            for (name, id) in [("A", "nodejs"), ("B", "cloudflare-workers")] {
                let repo = home.path().join(name);
                let root = repo.join("extensions");
                fs::create_dir_all(root.join("scripts/lib")).unwrap();
                write_extension_fixture(&root, id);
                fs::write(
                    root.join("homeboy-extension-root.json"),
                    r#"{"shared_assets":["scripts/lib"]}"#,
                )
                .unwrap();
                fs::write(root.join("scripts/lib/common.sh"), name).unwrap();
                if id == "nodejs" {
                    fs::write(
                        root.join("scripts/lib/local-workspace-install.sh"),
                        "install_workspace() { return 0; }\n",
                    )
                    .unwrap();
                    fs::create_dir_all(root.join("nodejs/scripts/deps")).unwrap();
                    fs::write(
                        root.join("nodejs/scripts/deps/deps-runner.sh"),
                        "#!/usr/bin/env bash\nset -euo pipefail\nsource \"$(dirname \"${BASH_SOURCE[0]}\")/../../../scripts/lib/local-workspace-install.sh\"\ncase \"${1:-}\" in install) install_workspace ;; *) exit 1 ;; esac\n",
                    )
                    .unwrap();
                }
                remotes.push(prepare_git_repo(&repo).expect("local git fixture"));
            }
            let source_a = format!(
                "file://{}",
                remotes[0].path().join("extension.git").display()
            );
            let source_b = format!(
                "file://{}",
                remotes[1].path().join("extension.git").display()
            );
            let installed = install(&source_a, Some("nodejs")).expect("install nodejs from A");
            update("nodejs", true, None).expect("same-source refresh");
            let shared = installed.path.parent().unwrap().join("scripts/lib");
            let snapshot = || {
                let mut files = fs::read_dir(&shared)
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (entry.file_name(), fs::read(entry.path()).unwrap())
                    })
                    .collect::<Vec<_>>();
                files.sort();
                files
            };
            let before = snapshot();
            let error = install(&source_b, Some("cloudflare-workers")).unwrap_err();
            let message = error.to_string();
            for expected in ["scripts/lib", "nodejs", &source_a, &source_b] {
                assert!(message.contains(expected), "{message}");
            }
            assert_eq!(
                snapshot(),
                before,
                "conflict must leave shared assets untouched"
            );
            assert!(Command::new("bash")
                .arg(installed.path.join("scripts/deps/deps-runner.sh"))
                .arg("install")
                .status()
                .unwrap()
                .success());
        });
    }

    #[test]
    fn nested_root_install_and_redirected_update() {
        with_isolated_home(|home| {
            let home = home.path();
            let nested_repo = home.join("nested-repo");
            let root = nested_repo.join("extensions");
            fs::create_dir_all(&root).unwrap();
            write_extension_fixture_with_version(&root, "wordpress", "2.0.0");
            write_declared_runtime_shared_assets(&root);
            fs::create_dir_all(nested_repo.join("crates/unrelated/src")).unwrap();
            fs::write(
                nested_repo.join("crates/unrelated/src/large"),
                vec![b'x'; 2 * 1024 * 1024],
            )
            .unwrap();
            let nested_remote = prepare_git_repo(&nested_repo).expect("nested git fixture");
            let nested_bare = nested_remote.path().join("extension.git");
            assert!(
                homeboy_test_support::git::GitFixture::new(&nested_bare).succeeds(&[
                    "config",
                    "uploadpack.allowFilter",
                    "true"
                ])
            );
            assert!(
                homeboy_test_support::git::GitFixture::new(&nested_bare).succeeds(&[
                    "config",
                    "uploadpack.allowAnyFilter",
                    "true"
                ])
            );
            let nested_url = format!("file://{}", nested_bare.display());

            let flat = home.join("flat-repo");
            fs::create_dir_all(&flat).unwrap();
            write_extension_fixture(&flat, "wordpress");
            let manifest_path = flat.join("wordpress/wordpress.json");
            let mut manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            manifest["source_url"] = serde_json::json!(nested_url);
            fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
            let flat_remote = prepare_git_repo(&flat).expect("flat git fixture");
            let flat_url = flat_remote.path().join("extension.git");
            let result = install(&flat_url.to_string_lossy(), Some("wordpress")).unwrap();
            update("wordpress", false, None).expect("redirect to nested root");
            assert_eq!(load_extension("wordpress").unwrap().version, "2.0.0");
            assert!(result.path.join(".homeboy-extension-root.json").is_file());
            assert!(home
                .join(".config/homeboy/extensions/dependency-adapters/examples/nodejs.json")
                .is_file());
            fs::remove_dir_all(&result.path).unwrap();
            let installed = install(&nested_url, Some("wordpress")).expect("nested URL install");
            assert!(installed
                .path
                .join(".homeboy-extension-root.json")
                .is_file());
            update("wordpress", true, None).expect("forced nested source_url re-clone");
            super::replace(&nested_url, Some("wordpress")).expect("nested URL repair");
            let error = install(&nested_url, Some("missing")).unwrap_err();
            assert!(error.to_string().contains("wordpress"), "{error}");
        });
    }

    #[test]
    fn nested_root_legacy_layout_wins() {
        with_isolated_home(|home| {
            let source = home.path().join("source");
            fs::create_dir_all(source.join("extensions")).unwrap();
            write_extension_fixture_with_version(&source, "wordpress", "1.0.0");
            write_extension_fixture_with_version(&source.join("extensions"), "wordpress", "2.0.0");
            write_declared_runtime_shared_assets(&source.join("extensions"));
            let target = home.path().join("installed");
            super::resolve_cloned_extension(&source, "wordpress", &target, "fixture").unwrap();
            let manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(target.join("wordpress.json")).unwrap())
                    .unwrap();
            assert_eq!(manifest["version"], "1.0.0");
        });
    }

    #[test]
    fn extracted_monorepo_update_replaces_an_incompatible_install() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = prepare_git_extension_repo(&source, "wordpress").expect("git fixture");
            let remote_url = remote.path().join("extension.git");

            let result = install(&remote_url.to_string_lossy(), Some("wordpress"))
                .expect("install extracted extension");
            assert!(!result.path.join(".git").exists());
            fs::write(
                result.manifest_path,
                serde_json::to_vec(&serde_json::json!({
                    "name": "wordpress",
                    "version": "1.0.0",
                    "requires": {"homeboy": ">=999.0.0"},
                    "notification_transports": [{"future_field": true}],
                    "source_url": remote_url,
                }))
                .unwrap(),
            )
            .unwrap();
            fs::remove_file(result.path.join(".source-url")).unwrap();
            assert!(load_extension("wordpress")
                .unwrap_err()
                .message
                .contains("requires homeboy >=999.0.0"));
            assert_eq!(
                source_metadata::resolve_source_url_read_only("wordpress").unwrap(),
                remote_url.to_string_lossy()
            );
            assert!(!result.path.join(".source-url").exists());

            write_extension_fixture_with_version(&source, "wordpress", "2.0.0");
            assert!(commit_all(&source, "update extension"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));

            update("wordpress", false, None).expect("update incompatible extracted extension");

            let updated = load_extension("wordpress").expect("updated extension");
            assert_eq!(updated.version, "2.0.0");
            assert_eq!(
                fs::read_to_string(result.path.join(".source-url"))
                    .expect("source url marker")
                    .trim(),
                remote_url.to_string_lossy()
            );
        });
    }

    #[test]
    fn extension_release_line_updates_a_replaced_monorepo_install() {
        with_isolated_home(|home| {
            let source = home.path().join("source-repo");
            fs::create_dir_all(&source).unwrap();
            let remote = prepare_git_extension_repo(&source, "wordpress").expect("git fixture");
            let url = format!("file://{}", remote.path().join("extension.git").display());
            let tag_a = "wordpress-v1.0.0";
            assert!(homeboy_test_support::git::GitFixture::new(&source).succeeds(&["tag", tag_a]));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", tag_a]));
            refresh(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
                None,
            )
            .expect("install a legacy managed snapshot");
            let replaced = super::replace_with_revision(&url, Some("wordpress"), Some(tag_a))
                .expect("replace at tag A");
            assert!(!replaced.linked);
            assert_eq!(load_extension("wordpress").unwrap().version, "1.0.0");
            assert_eq!(
                read_source_url(&replaced.new_path).as_deref(),
                Some(url.as_str())
            );
            assert_eq!(
                super::update::read_source_requested_ref(&replaced.new_path).as_deref(),
                Some(tag_a)
            );

            write_extension_fixture_with_version(&source, "wordpress", "1.0.10");
            assert!(commit_all(&source, "release B"));
            let tag_b = "wordpress-v1.0.10";
            assert!(
                homeboy_test_support::git::GitFixture::new(&source).succeeds(&[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.com",
                    "tag",
                    "-a",
                    tag_b,
                    "-m",
                    "release B"
                ])
            );
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", tag_b]));
            let revision_b = homeboy_test_support::git::GitFixture::new(&source)
                .optional_output(&["rev-parse", "HEAD"])
                .unwrap();

            write_extension_fixture_with_version(&source, "wordpress", "99.0.0");
            assert!(commit_all(&source, "unrelated release"));
            for tag in [
                "nodejs-v99.0.0",
                "wordpress-99.0.0",
                "wordpress-v99.0.0-rc.1",
            ] {
                assert!(homeboy_test_support::git::GitFixture::new(&source).succeeds(&["tag", tag]));
                assert!(homeboy_test_support::git::GitFixture::new(&source)
                    .succeeds(&["push", "origin", tag]));
            }
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));

            let updated = update("wordpress", false, None).expect("update to release B");
            assert_eq!(load_extension("wordpress").unwrap().version, "1.0.10");
            assert_eq!(
                updated.source_update.new_source_revision.as_deref(),
                Some(revision_b.as_str())
            );
            assert_eq!(
                super::update::read_source_requested_ref(&updated.path).as_deref(),
                Some(tag_a)
            );
            let sweep = update_all(false, |_, _, _| Ok(())).unwrap();
            assert_eq!(
                sweep.updated[0].source_update.update_note.as_deref(),
                Some("Extension source is up to date.")
            );
        });
    }

    #[test]
    fn extension_release_line_repairs_a_managed_snapshot_or_explains_reinstall() {
        with_isolated_home(|home| {
            let source = home.path().join("source-repo");
            fs::create_dir_all(&source).unwrap();
            let remote = prepare_git_extension_repo(&source, "wordpress").expect("git fixture");
            let url = format!("file://{}", remote.path().join("extension.git").display());
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["tag", "wordpress-v1.0.0"]));
            let legacy = refresh(
                &source.join("wordpress").to_string_lossy(),
                Some("wordpress"),
                None,
            )
            .expect("stage a managed snapshot");
            assert!(legacy.path.is_symlink());
            let snapshot = fs::read_link(&legacy.path).unwrap();
            let error = update("wordpress", false, None).expect_err("snapshot cannot be updated");
            assert!(error
                .to_string()
                .contains("managed local snapshot with no recoverable Git origin"));
            assert!(error.hints.iter().any(|hint| hint
                .message
                .contains("homeboy extension install <git-url> --id wordpress --replace")));
            assert!(legacy.path.is_symlink());

            let manifest_path = snapshot.join("wordpress.json");
            let mut manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            manifest["source_url"] = serde_json::json!(url);
            fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            // Refreshing without a revision leaves no requested ref, like a
            // legacy snapshot. The default branch stays at A, so recovering
            // the release line matters.
            assert!(!legacy
                .path
                .parent()
                .unwrap()
                .join(".wordpress.source-requested-ref")
                .exists());
            write_extension_fixture_with_version(&source, "wordpress", "1.1.0");
            assert!(commit_all(&source, "next release"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["tag", "wordpress-v1.1.0"]));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "--tags"]));

            let sweep = update_all(false, |_, _, _| Ok(())).unwrap();
            assert!(
                sweep.skipped_details.is_empty(),
                "{:?}",
                sweep.skipped_details
            );
            assert_eq!(sweep.repaired_source_metadata.len(), 1);
            assert_eq!(load_extension("wordpress").unwrap().version, "1.1.0");
            assert!(!legacy.path.is_symlink());
            assert_eq!(read_source_url(&legacy.path).as_deref(), Some(url.as_str()));
            assert!(
                snapshot.is_dir(),
                "migration must not delete the snapshot target"
            );
        });
    }

    #[test]
    fn extracted_monorepo_update_keeps_existing_install_when_validation_fails() {
        with_isolated_home(|home| {
            let home = home.path();
            let source = home.join("source-repo");
            fs::create_dir_all(&source).expect("source repo");
            let remote = match prepare_git_extension_repo(&source, "wordpress") {
                Some(remote) => remote,
                None => return,
            };
            let remote_url = remote.path().join("extension.git");

            let result = install(&remote_url.to_string_lossy(), Some("wordpress"))
                .expect("install extracted extension");

            fs::write(source.join("wordpress/wordpress.json"), "not json")
                .expect("write invalid manifest");
            assert!(commit_all(&source, "break extension manifest"));
            assert!(homeboy_test_support::git::GitFixture::new(&source)
                .succeeds(&["push", "origin", "HEAD"]));

            assert!(update("wordpress", false, None).is_err());

            let current = load_extension("wordpress").expect("previous extension remains loadable");
            assert_eq!(current.version, "1.0.0");
            assert!(
                result.path.join("wordpress.json").exists(),
                "failed update must leave the prior install in place"
            );
        });
    }

    #[test]
    fn copied_extension_manifest_source_metadata_repairs_source_url() {
        with_isolated_home(|home| {
            let extensions_dir = home.path().join(".config/homeboy/extensions");
            let extension_dir = extensions_dir.join("rust");
            fs::create_dir_all(&extension_dir).expect("extension dir");
            fs::write(
                extension_dir.join("rust.json"),
                r#"{
  "name": "rust extension",
  "version": "1.0.0",
  "source_url": "https://github.com/Extra-Chill/homeboy-extensions"
}"#,
            )
            .expect("extension manifest");

            let source =
                source_metadata::resolve_source_url("rust").expect("manifest source repair");

            assert_eq!(
                source.url,
                "https://github.com/Extra-Chill/homeboy-extensions"
            );
            let repair = source.repair.expect("repair result");
            assert_eq!(
                repair.source_url,
                "https://github.com/Extra-Chill/homeboy-extensions"
            );
            assert!(repair.reason.contains("manifest source_url"));
            assert_eq!(
                fs::read_to_string(extension_dir.join(".source-url"))
                    .expect("source url marker")
                    .trim(),
                "https://github.com/Extra-Chill/homeboy-extensions"
            );
        });
    }

    #[test]
    fn unknown_manifest_field_does_not_supply_update_source_or_repair_metadata() {
        with_isolated_home(|home| {
            let extension_dir = home.path().join(".config/homeboy/extensions/custom");
            fs::create_dir_all(&extension_dir).expect("extension dir");
            fs::write(
                extension_dir.join("custom.json"),
                r#"{
  "name": "custom extension",
  "version": "1.0.0",
  "sourceUrl": "https://example.com/custom.git"
}"#,
            )
            .expect("extension manifest");

            let before = fs::read(extension_dir.join("custom.json")).unwrap();
            source_metadata::resolve_source_url_read_only("custom")
                .expect_err("opaque fields do not confer source authority");
            source_metadata::resolve_source_url("custom")
                .expect_err("source authority cannot be repaired from opaque fields");
            assert!(!extension_dir.join(".source-url").exists());
            assert_eq!(fs::read(extension_dir.join("custom.json")).unwrap(), before);
        });
    }

    #[test]
    #[cfg(unix)]
    fn linked_monorepo_subdir_extension_resolves_source_from_git_origin() {
        with_isolated_home(|home| {
            let monorepo = home.path().join("checkouts/extensions-monorepo");
            write_extension_fixture(&monorepo, "custom");
            if !homeboy_test_support::git::GitFixture::new(&monorepo).succeeds(&["init", "--quiet"])
                || !homeboy_test_support::git::GitFixture::new(&monorepo).succeeds(&[
                    "remote",
                    "add",
                    "origin",
                    "https://example.com/extensions.git",
                ])
            {
                return;
            }

            let extensions_dir = home.path().join(".config/homeboy/extensions");
            fs::create_dir_all(&extensions_dir).expect("extensions dir");
            std::os::unix::fs::symlink(monorepo.join("custom"), extensions_dir.join("custom"))
                .expect("link extension");

            let source = source_metadata::resolve_source_url("custom")
                .expect("linked extension resolves its git origin");

            assert_eq!(source.url, "https://example.com/extensions.git");
            assert!(source.repair.is_none());
        });
    }

    #[test]
    fn copied_unknown_extension_missing_source_metadata_is_actionable_error() {
        with_isolated_home(|home| {
            let extensions_dir = home.path().join(".config/homeboy/extensions");
            write_extension_fixture(&extensions_dir, "custom");
            let extension_dir = extensions_dir.join("custom");

            let err = source_metadata::resolve_source_url("custom")
                .expect_err("unknown source stays unresolved");
            let text = err.to_string();
            let hints = err
                .hints
                .iter()
                .map(|hint| hint.message.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            assert!(text.contains("no source_url or .source-url metadata"));
            assert!(hints.contains("homeboy extension install <url> --id custom"));
            assert!(hints.contains(&extension_dir.to_string_lossy().to_string()));
        });
    }

    #[test]
    fn update_all_reports_actionable_missing_source_metadata_skip() {
        with_isolated_home(|home| {
            let extensions_dir = home.path().join(".config/homeboy/extensions");
            write_extension_fixture(&extensions_dir, "custom");

            let result = update_all(false, |_, _, _| Ok(())).unwrap();

            assert_eq!(result.skipped, vec!["custom"]);
            assert_eq!(result.skipped_details.len(), 1);
            assert_eq!(result.skipped_details[0].extension_id, "custom");
            assert!(result.skipped_details[0]
                .reason
                .contains("no source_url or .source-url metadata"));
            assert!(result.skipped_details[0]
                .hints
                .iter()
                .any(|hint| hint.contains("homeboy extension install <url> --id custom")));
        });
    }

    /// Regression for Extra-Chill/homeboy#1181: tarball / plain-directory
    /// installs (no `.git`) are clean; a git checkout is clean until it has
    /// untracked or modified files.
    #[test]
    fn is_workdir_clean_treats_non_git_as_clean_and_untracked_as_dirty() {
        let plain = TempDir::new().expect("create tempdir");
        std::fs::write(plain.path().join("some-file.txt"), "content").expect("write file");
        assert!(homeboy_core::git::is_workdir_clean_or_not_git(plain.path()));

        let repo = TempDir::new().expect("create tempdir");
        if !homeboy_test_support::git::GitFixture::new(repo.path()).succeeds(&["init", "--quiet"]) {
            return;
        }
        assert!(homeboy_core::git::is_workdir_clean_or_not_git(repo.path()));
        std::fs::write(repo.path().join("untracked.txt"), "hi").expect("write untracked file");
        assert!(!homeboy_core::git::is_workdir_clean_or_not_git(repo.path()));
    }
}

/// Provider that wires the extension install runner into core's
/// `component_install_provider` hook.
pub struct ExtensionComponentInstallRunner;

impl homeboy_core::component_install_provider::ComponentInstallRunner
    for ExtensionComponentInstallRunner
{
    fn install_for_component(
        &self,
        component: &homeboy_core::component::Component,
        source: &str,
    ) -> homeboy_core::Result<homeboy_core::component_install_provider::ComponentInstallResult>
    {
        let result = install_for_component(component, source, None)?;
        Ok(
            homeboy_core::component_install_provider::ComponentInstallResult {
                source: result.source,
                installed: result
                    .installed
                    .into_iter()
                    .map(
                        |e| homeboy_core::component_install_provider::InstalledExtensionResult {
                            extension_id: e.extension_id,
                            path: e.path,
                            source_revision: e.source_revision,
                        },
                    )
                    .collect(),
                skipped: result.skipped,
            },
        )
    }
}

/// Register the extension install runner with core. Call once at startup.
pub fn register_component_install_runner() {
    homeboy_core::component_install_provider::register_component_install_runner(Box::new(
        ExtensionComponentInstallRunner,
    ));
}
