//! Project-declared release-asset deploy source (`"deploy_source": "release"`).
//!
//! A component inside a monorepo has a checkout, so a default deploy would
//! build it from that checkout. When its project declares release sourcing,
//! the component is instead bound to its own published release: Homeboy treats
//! it exactly like a checkout-less release-asset component, so its version,
//! release tag (`<component-id>-vX.Y.Z`), asset (`<id>.zip`), changelog, and
//! `--outdated` comparison all come from that release (#20586).

use std::path::Path;

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git::release_download::parse_github_url;
use homeboy_core::project::{Project, ProjectDeploySource};

use super::types::DeployConfig;

/// Whether this deploy installs project components from their latest release.
///
/// An explicit source selector (`--ref`, `--head`, `--tagged`), a prepared
/// projection, or a caller-prepared artifact overrides the project default.
pub(super) fn deploys_from_release(project: &Project, config: &DeployConfig) -> bool {
    project.deploy_source == ProjectDeploySource::Release
        && !config.head
        && !config.tagged
        && !config.has_requested_refs()
        && !config.skip_build
        && config.prepared_artifact.is_none()
        && config.prepared_projection.is_none()
}

/// Preview the complete published package set for the project-wide latest-release selection.
pub(crate) fn previews_release_packages(project: &Project, config: &DeployConfig) -> bool {
    config.dry_run
        && config.outdated
        && !config.check
        && !config.all
        && config.component_ids.is_empty()
        && config.expected_version.is_none()
        && config.pinned_release_assets.is_empty()
        && deploys_from_release(project, config)
}

pub(crate) fn uses_release_package(component: &Component) -> bool {
    component.deploy_config().uses_build_artifact() && !component.is_file_component()
}

/// Detach each artifact component from its checkout so deploy decisions read
/// GitHub releases. Retain the source location only for tagged changelog reads.
///
/// The repository is the component's `remote_url`, or the checkout's `origin`.
/// A component with no GitHub repository fails closed rather than silently
/// falling back to a checkout build.
pub(crate) fn bind_release_sources(
    project: &Project,
    config: &DeployConfig,
    components: &mut [Component],
) -> Result<()> {
    if !deploys_from_release(project, config) {
        return Ok(());
    }
    for component in components {
        if config.pinned_release_asset(&component.id).is_some()
            || !uses_release_package(component)
            || !component.has_local_checkout()
        {
            continue;
        }
        let Some(remote_url) =
            release_remote_url(component, true).filter(|url| parse_github_url(url).is_some())
        else {
            return Err(Error::validation_invalid_argument(
                "deploy_source",
                format!(
                    "project deploy_source 'release' requires a GitHub repository for component '{}'",
                    component.id
                ),
                None,
                Some(vec![
                    "Set the component's remote_url, or give its checkout a GitHub origin remote."
                        .to_string(),
                    "Pass --ref <git-ref> to build this deploy from source instead.".to_string(),
                ]),
            ));
        };
        component.remote_url = Some(remote_url);
        component.release_source_subpath = homeboy_core::git::output_allow_empty(
            Path::new(&component.local_path),
            &["rev-parse", "--show-prefix"],
        );
        component.release_source_checkout = Some(std::mem::take(&mut component.local_path));
    }
    Ok(())
}

/// Use checkout origin only when release sourcing has been explicitly selected.
pub(crate) fn release_remote_url(component: &Component, allow_origin: bool) -> Option<String> {
    component.remote_url.clone().or_else(|| {
        if allow_origin && component.has_local_checkout() {
            homeboy_core::git::remote_origin_url(Path::new(&component.local_path))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{release_artifact_plan, ReleaseArtifactPlan};
    use homeboy_core::test_support::run_git_command as git;

    fn monorepo_component(root: &Path, id: &str) -> Component {
        let local = root.join("plugins").join(id);
        std::fs::create_dir_all(&local).expect("component dir");
        Component {
            id: id.to_string(),
            local_path: local.display().to_string(),
            build_artifact: Some(format!("build/{id}.zip")),
            ..Component::default()
        }
    }

    fn release_project() -> Project {
        Project {
            deploy_source: ProjectDeploySource::Release,
            ..Project::default()
        }
    }

    #[test]
    fn deploy_source_release_is_declared_in_project_config() {
        let project: Project =
            serde_json::from_value(serde_json::json!({ "deploy_source": "release" }))
                .expect("project");
        assert_eq!(project.deploy_source, ProjectDeploySource::Release);
        let default: Project = serde_json::from_value(serde_json::json!({})).expect("project");
        assert_eq!(default.deploy_source, ProjectDeploySource::Checkout);
        assert!(serde_json::to_value(&default)
            .expect("serialize")
            .get("deploy_source")
            .is_none());
    }

    /// `--ref` (and the other explicit source selectors) keep building from
    /// the checkout; release sourcing is only the unattended default.
    #[test]
    fn explicit_source_selectors_override_release_sourcing() {
        let project = release_project();
        assert!(deploys_from_release(&project, &DeployConfig::default()));
        assert!(deploys_from_release(
            &project,
            &DeployConfig {
                outdated: true,
                ..DeployConfig::default()
            }
        ));
        for config in [
            DeployConfig {
                requested_ref: Some("abc123".to_string()),
                ..DeployConfig::default()
            },
            DeployConfig {
                head: true,
                ..DeployConfig::default()
            },
            DeployConfig {
                tagged: true,
                ..DeployConfig::default()
            },
            DeployConfig {
                skip_build: true,
                ..DeployConfig::default()
            },
        ] {
            assert!(!deploys_from_release(&project, &config));
        }
        assert!(!deploys_from_release(
            &Project::default(),
            &DeployConfig::default()
        ));
    }

    #[test]
    fn monorepo_component_binds_to_its_repository_release() {
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "--quiet"]);
        git(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Extra-Chill/extrachill.git",
            ],
        );
        let mut components = vec![monorepo_component(repo.path(), "extrachill-users")];

        bind_release_sources(
            &release_project(),
            &DeployConfig::default(),
            &mut components,
        )
        .expect("bind");

        let component = &components[0];
        assert!(!component.has_local_checkout());
        assert_eq!(
            component.remote_url.as_deref(),
            Some("https://github.com/Extra-Chill/extrachill.git")
        );
    }

    #[test]
    fn release_changelog_prefers_zip_then_fetches_the_monorepo_tag() {
        use std::io::Write;

        let _env = homeboy_core::test_support::env_lock();
        let upstream = homeboy_test_support::git::repo();
        let target = "docs/CHANGELOG.md";
        let source = "plugins/widget/docs/CHANGELOG.md";
        let changelog = "# Changelog\n\n## [1.2.0]\n### Added\n- from the tag\n";
        homeboy_test_support::git::commit_file(upstream.path(), source, changelog, "release");
        let tag = "widget-v1.2.0";
        git(upstream.path(), &["tag", tag]);

        let clone = tempfile::tempdir().expect("clone dir");
        git(
            clone.path(),
            &["clone", "--no-tags", upstream.path().to_str().unwrap(), "."],
        );
        let remote = "https://github.com/acme/deploy-changelog-fixture";
        git(
            clone.path(),
            &[
                "config",
                &format!("url.{}.insteadOf", upstream.path().display()),
                remote,
            ],
        );
        std::fs::write(
            clone.path().join(source),
            changelog.replace("from the tag", "unreleased draft"),
        )
        .expect("dirty checkout");
        let mut components = [Component {
            remote_url: Some(remote.to_string()),
            changelog_target: Some(target.to_string()),
            ..monorepo_component(clone.path(), "widget")
        }];
        bind_release_sources(
            &release_project(),
            &DeployConfig::default(),
            &mut components,
        )
        .expect("bind");
        let component = &components[0];
        assert!(!component.has_local_checkout());
        assert_eq!(
            component.release_source_subpath.as_deref(),
            Some("plugins/widget/")
        );

        for (entry, expected) in [
            ("widget/docs/CHANGELOG.md", "from the zip"),
            ("widget/README.md", "from the tag"),
        ] {
            let mut artifact = tempfile::NamedTempFile::new().expect("artifact");
            let mut zip = zip::ZipWriter::new(artifact.as_file_mut());
            zip.start_file(entry, zip::write::FileOptions::default())
                .expect("zip entry");
            zip.write_all(changelog.replace("from the tag", "from the zip").as_bytes())
                .expect("zip contents");
            zip.finish().expect("finish zip");
            drop(zip);

            let log = homeboy_version::changelog::deployment_changes(
                component,
                Some("1.1.0"),
                Some("1.2.0"),
                Some(tag),
                Some(artifact.path()),
            );
            assert_eq!(log.warning, None);
            assert_eq!(
                log.changes
                    .iter()
                    .map(|entry| entry.text.as_str())
                    .collect::<Vec<_>>(),
                [expected]
            );
            let fetched =
                homeboy_core::git::output_allow_empty(clone.path(), &["tag", "--list", tag])
                    .expect("list tag");
            assert_eq!(fetched, if expected == "from the zip" { "" } else { tag });
        }
    }

    #[test]
    fn component_without_github_repository_fails_closed() {
        let repo = tempfile::tempdir().expect("repo");
        git(repo.path(), &["init", "--quiet"]);
        let mut components = vec![monorepo_component(repo.path(), "extrachill-users")];

        let error = bind_release_sources(
            &release_project(),
            &DeployConfig::default(),
            &mut components,
        )
        .expect_err("must fail");
        assert!(error.message.contains("extrachill-users"), "{error:?}");
        assert!(components[0].has_local_checkout());
    }

    /// The bound component resolves its newest `<id>-vX.Y.Z` release and that
    /// release's `<id>.zip`, ignoring sibling component tags.
    #[cfg(unix)]
    #[test]
    fn bound_component_resolves_its_prefixed_release_asset() {
        let _lock = homeboy_core::test_support::env_lock();
        let bin = tempfile::tempdir().expect("bin");
        let write = |name: &str, script: &str| {
            homeboy_test_support::write_executable(bin.path().join(name), script, 0o755)
                .expect("fake binary");
        };
        write("gh", "#!/bin/sh\necho fake-test-token\n");
        write(
            "curl",
            "#!/bin/sh\ncat > /dev/null 2>&1\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  \
             *git/matching-refs/tags/*) printf '%s' '[{\"ref\":\"refs/tags/rel-users-v0.87.0\"},{\"ref\":\"refs/tags/rel-users-v0.88.0\"},{\"ref\":\"refs/tags/rel-users-v0.89.0-rc.1\"}]'; printf '\\n200' ;;\n  \
             *releases/tags/rel-users-v0.88.0*) printf '%s' '{\"draft\":false,\"prerelease\":false}'; printf '\\n200' ;;\n  \
             *) printf '\\n404' ;;\nesac\n",
        );
        let mut path = bin.path().as_os_str().to_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", path);

        let repo = tempfile::tempdir().expect("repo");
        let mut components = vec![Component {
            remote_url: Some("https://github.com/Extra-Chill-Test/release-source-monorepo".into()),
            ..monorepo_component(repo.path(), "rel-users")
        }];
        bind_release_sources(
            &release_project(),
            &DeployConfig::default(),
            &mut components,
        )
        .expect("bind");
        let component = &components[0];

        assert_eq!(
            crate::planning::local_deploy_version(component).as_deref(),
            Some("0.88.0"),
            "the deploy version is the latest stable release, not the checkout"
        );
        match release_artifact_plan(component, &DeployConfig::default(), false, false) {
            ReleaseArtifactPlan::Reuse { url, tag } => {
                assert_eq!(tag, "rel-users-v0.88.0");
                assert!(
                    url.ends_with("/releases/download/rel-users-v0.88.0/rel-users.zip"),
                    "{url}"
                );
            }
            ReleaseArtifactPlan::LocalBuild { reason } => panic!("local build: {reason}"),
        }

        // `--outdated` compares the latest release with the installed version:
        // unreleased commits on main do not make an installed release outdated.
        for (installed, ready) in [("0.88.0", false), ("0.87.0", true)] {
            let remote =
                std::collections::HashMap::from([(component.id.clone(), installed.to_string())]);
            let steps = crate::planning::plan_outdated_steps(
                std::slice::from_ref(component),
                &remote,
                &Default::default(),
            );
            assert_eq!(
                steps[0].status == homeboy_core::plan::PlanStepStatus::Ready,
                ready,
                "installed {installed}"
            );
        }
    }
}
