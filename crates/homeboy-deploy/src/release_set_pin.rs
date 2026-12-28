//! Pin a planned deploy selection as a `homeboy/release-set/v1` manifest.
//!
//! A release-backed `--outdated` plan selects each component's latest release
//! asset. Emitting that selection with the exact asset bytes lets a caller gate
//! the plan and then deploy exactly it with `--release-set`, instead of letting
//! the live run re-resolve "latest".

use std::collections::HashMap;

use homeboy_core::error::{Error, Result};
use homeboy_core::git::release_download::ReleaseArtifactStore;
use homeboy_core::release_set::{ReleaseSetManifest, RELEASE_SET_SCHEMA};

use super::execution::{
    release_artifact_plan, resolve_planned_release_artifact, ReleaseArtifactPlan,
};
use super::types::{
    DeployArtifactSource, DeployConfig, DeployOrchestrationResult, PinnedReleaseAsset,
};

/// Build the release set a dry-run plan would deploy.
///
/// Every planned component must deploy a release asset; the asset is resolved
/// and hashed now so the manifest pins bytes, not just a tag. A plan with no
/// selected components yields an empty set.
pub fn plan_release_set(
    project_id: &str,
    config: &DeployConfig,
    plan: &DeployOrchestrationResult,
) -> Result<ReleaseSetManifest> {
    if !config.dry_run || config.package_only {
        return Err(emit_error(
            "a release set can only be emitted from a --dry-run plan without --package-only",
        ));
    }
    if plan.summary.failed > 0 {
        return Err(emit_error(
            "the plan reported failures; refusing to pin a partial selection",
        ));
    }
    let project = homeboy_core::project::load(project_id)?;
    // Already-current preview rows carry packages for gates but never ship.
    let shipping: Vec<_> = plan
        .results
        .iter()
        .filter(|row| row.status != "current")
        .collect();
    if shipping.is_empty() {
        return Ok(ReleaseSetManifest {
            schema: RELEASE_SET_SCHEMA.to_string(),
            components: Vec::new(),
        });
    }
    let preview_packages = super::release_source::previews_release_packages(&project, config);
    for row in &shipping {
        if row.artifact_source != Some(DeployArtifactSource::ReleaseAsset) {
            return Err(emit_error(format!(
                "component '{}' would not deploy a release asset; only release-asset deploys can be pinned",
                row.id
            )));
        }
    }
    let ids: Vec<_> = shipping.iter().map(|row| row.id.clone()).collect();
    let mut loaded = super::planning::load_project_components_with_projection(
        &project,
        &ids,
        false,
        config.prepared_projection.as_ref(),
    )?;
    // The plan may have treated a checked-out monorepo component as a
    // release source. Reapply that binding before checking for selection drift.
    super::release_source::bind_release_sources(&project, config, &mut loaded.deployable)?;
    let selected: HashMap<_, _> = loaded
        .deployable
        .iter()
        .map(|component| (component.id.as_str(), component))
        .collect();
    let mut store = ReleaseArtifactStore::default();
    let mut components = Vec::with_capacity(shipping.len());
    for row in &shipping {
        let component = selected
            .get(row.id.as_str())
            .copied()
            .ok_or_else(|| emit_error(format!("component '{}' is no longer deployable", row.id)))?;
        let ReleaseArtifactPlan::Reuse { url, tag } = release_artifact_plan(
            component,
            config,
            component.deploy_config().is_git_deploy(),
            component.is_file_component(),
        ) else {
            return Err(emit_error(format!(
                "component '{}' no longer plans a release asset",
                row.id
            )));
        };
        let preview_digest = if preview_packages {
            if row.deployed_ref.as_deref() != Some(tag.as_str()) {
                return Err(emit_error(format!(
                    "component '{}' release tag changed while pinning (now {tag})",
                    row.id
                )));
            }
            Some(row.content_key.as_deref().ok_or_else(|| {
                emit_error(format!(
                    "component '{}' has no preview package digest",
                    row.id
                ))
            })?)
        } else {
            if row.artifact_path.as_deref() != Some(url.as_str()) {
                return Err(emit_error(format!(
                    "component '{}' release selection changed while pinning (planned {}, now {url})",
                    row.id,
                    row.artifact_path.as_deref().unwrap_or("none")
                )));
            }
            None
        };
        let artifact = resolve_planned_release_artifact(component, config, &tag, &mut store)?;
        if preview_digest.is_some_and(|digest| digest != artifact.sha256) {
            return Err(emit_error(format!(
                "component '{}' release bytes changed while pinning",
                row.id
            )));
        }
        let version = homeboy_version::component_release_tag_version(component, &tag)
            .ok()
            .flatten()
            .or_else(|| row.local_version.clone());
        components.push(PinnedReleaseAsset::release_set_entry(
            &row.id, &artifact, version,
        ));
    }
    Ok(ReleaseSetManifest {
        schema: RELEASE_SET_SCHEMA.to_string(),
        components,
    })
}

fn emit_error(message: impl Into<String>) -> Error {
    Error::validation_invalid_argument("emit_release_set", message.into(), None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::git::release_download::ReleaseArtifact;

    #[cfg(unix)]
    #[test]
    fn mixed_release_project_plans_pins_and_deploys_one_set() {
        use homeboy_core::project::{
            self, Project, ProjectComponentAttachment, ProjectDeploySource,
        };
        use homeboy_core::server::{self, Server};
        use homeboy_core::test_support::{run_git_command as git, with_isolated_home};
        use std::io::Write;

        with_isolated_home(|home| {
            let root = home.path();
            let mono = root.join("monorepo");
            let plugin = mono.join("plugins/inside");
            let target = root.join("target");
            let registry = root.join(".config/homeboy/components");
            for dir in [&plugin, &target, &registry] {
                std::fs::create_dir_all(dir).unwrap();
            }
            git(&mono, &["init", "--quiet"]);
            git(
                &mono,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/fixture/mixed-monorepo",
                ],
            );
            let portable = |id: &str| {
                serde_json::json!({
                    "id": id,
                    "remote_path": id,
                    "build_artifact": format!("build/{id}.zip"),
                    "extract_command": "unzip -oq {{artifact}} -d {{targetDir}}",
                    "version_targets": [{"file": "plugin.php", "pattern": "Version: ([0-9.]+)"}]
                })
            };
            std::fs::write(plugin.join("homeboy.json"), portable("inside").to_string()).unwrap();
            std::fs::write(plugin.join("plugin.php"), "Version: 9.9.9\n").unwrap();
            std::fs::write(
                registry.join("outside.json"),
                r#"{"remote_url":"https://github.com/fixture/mixed-external"}"#,
            )
            .unwrap();
            server::save(&Server {
                id: "local".into(),
                host: "localhost".into(),
                user: "test".into(),
                port: 22,
                aliases: Vec::new(),
                identity_file: None,
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            })
            .unwrap();
            project::save(&Project {
                id: "mixed".into(),
                server_id: Some("local".into()),
                base_path: Some(target.display().to_string()),
                deploy_source: ProjectDeploySource::Release,
                components: vec![
                    ProjectComponentAttachment {
                        id: "outside".into(),
                        ..Default::default()
                    },
                    ProjectComponentAttachment {
                        id: "inside".into(),
                        local_path: plugin.display().to_string(),
                        ..Default::default()
                    },
                ],
                ..Project::default()
            })
            .unwrap();

            let mut curl = format!(
                r#"#!/bin/sh
cat >/dev/null
for arg do last="$arg"; done
case "$last" in
    */mixed-external/git/matching-refs/tags/*) printf '[]\n200'; exit ;;
    */mixed-monorepo/git/matching-refs/tags/*) printf '%s\n200' '[{{"ref":"refs/tags/inside-v2.0.0"}}]'; exit ;;
    */mixed-external/releases/latest) printf '%s\n200' '{{"tag_name":"v1.0.0"}}'; exit ;;
    */mixed-external/*/homeboy.json|*/mixed-external/*/homeboy.json\?*) printf '%s\n200' '{}'; exit ;;
    */git/ref/tags/*) printf '%s\n200' '{{"object":{{"type":"commit","sha":"0123456789abcdef0123456789abcdef01234567"}}}}'; exit ;;
esac
"#,
                portable("outside")
            );
            let releases = [
                ("outside", "v1.0.0", "1.0.0", "mixed-external"),
                ("inside", "inside-v2.0.0", "2.0.0", "mixed-monorepo"),
            ];
            let mut digests = Vec::new();
            for (id, tag, version, repo) in releases {
                let installed = target.join(id);
                std::fs::create_dir(&installed).unwrap();
                std::fs::write(installed.join("plugin.php"), "Version: 0.9.0\n").unwrap();
                let archive = root.join(format!("{id}.zip"));
                let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
                zip.start_file("plugin.php", zip::write::FileOptions::default())
                    .unwrap();
                writeln!(zip, "Version: {version}").unwrap();
                zip.finish().unwrap();
                let digest = crate::sha256_file(&archive).unwrap();
                let metadata = serde_json::json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": [{
                    "name": format!("{id}.zip"),
                    "url": format!("https://api.github.com/repos/fixture/{repo}/releases/assets/1"),
                    "size": std::fs::metadata(&archive).unwrap().len(),
                    "digest": format!("sha256:{digest}")
                }]});
                curl.push_str(&format!(
                    r#"case "$last" in
    */{repo}/releases/tags/{tag})
        printf '%s' '{metadata}'
        for arg do if [ "$arg" = '-w' ]; then printf '\n200'; fi; done
        exit 0 ;;
    */{repo}/releases/assets/1)
        while [ "$#" -gt 0 ]; do
            if [ "$1" = '-o' ]; then cp '{}' "$2"; exit $?; fi
            shift
        done ;;
esac
"#,
                    archive.display()
                ));
                digests.push(digest);
            }
            curl.push_str("printf '\\n404'\n");
            let _github = crate::test_support::OfflineGithub::with_binaries(
                "#!/bin/sh\necho fixture-token\n",
                &curl,
            );

            let preview = DeployConfig {
                dry_run: true,
                outdated: true,
                ..Default::default()
            };
            let plan = crate::run("mixed", &preview).expect("preview mixed project");
            assert_eq!(plan.results.len(), 2, "{:?}", plan.results);
            let manifest = plan_release_set("mixed", &preview, &plan).expect("emit both pins");
            assert_eq!(manifest.components.len(), 2);
            for (entry, ((id, tag, version, _), hash)) in manifest
                .components
                .iter()
                .zip(releases.into_iter().zip(digests))
            {
                assert_eq!(entry.id, id);
                assert_eq!(entry.requested_ref, tag);
                assert_eq!(entry.version.as_deref(), Some(version));
                assert_eq!(entry.artifact.as_ref().unwrap().sha256, hash);
            }
            let manifest =
                ReleaseSetManifest::parse_json(&serde_json::to_string(&manifest).unwrap())
                    .expect("reload the emitted manifest");
            let mut apply = DeployConfig {
                component_ids: manifest
                    .components
                    .iter()
                    .map(|entry| entry.id.clone())
                    .collect(),
                pinned_release_assets: manifest
                    .components
                    .iter()
                    .map(|entry| {
                        (
                            entry.id.clone(),
                            PinnedReleaseAsset::from_release_set_entry(entry).unwrap(),
                        )
                    })
                    .collect(),
                ..Default::default()
            };
            let original = std::mem::replace(
                &mut apply
                    .pinned_release_assets
                    .get_mut("inside")
                    .unwrap()
                    .sha256,
                "0".repeat(64),
            );
            let error = crate::run("mixed", &apply).expect_err("refuse changed bytes");
            assert!(
                error.message.contains("no longer matches the release set"),
                "{error}"
            );
            for (id, ..) in releases {
                assert_eq!(
                    std::fs::read_to_string(target.join(id).join("plugin.php")).unwrap(),
                    "Version: 0.9.0\n"
                );
            }
            apply
                .pinned_release_assets
                .get_mut("inside")
                .unwrap()
                .sha256 = original;
            let result = crate::run("mixed", &apply).expect("apply both pins");
            assert_eq!(result.summary.succeeded, 2, "{:?}", result.results);
            // Release previews keep current rows (with packages) for gates;
            // after the apply nothing is left to ship.
            let recheck = crate::run("mixed", &preview).expect("recheck installed versions");
            assert!(
                recheck.results.iter().all(|row| row.status == "current"),
                "{:?}",
                recheck.results
            );
            for (id, _, version, _) in releases {
                assert_eq!(
                    std::fs::read_to_string(target.join(id).join("plugin.php")).unwrap(),
                    format!("Version: {version}\n")
                );
            }
        });
    }

    fn asset(tag: &str, sha256: &str) -> ReleaseArtifact {
        ReleaseArtifact {
            path: "/tmp/fixture.zip".into(),
            tag: tag.to_string(),
            commit: None,
            url: format!("https://github.com/acme/fixture/releases/download/{tag}/fixture.zip"),
            name: "fixture.zip".to_string(),
            size: 3,
            sha256: sha256.to_string(),
        }
    }

    /// emit → parse → deploy pin round trip: the emitted manifest pins the
    /// planned asset, accepts the same bytes, and refuses a republished asset
    /// or a newer release before anything reaches the remote.
    #[test]
    fn emitted_release_set_pins_exact_asset_and_refuses_drift() {
        let planned = asset("v1.2.3", "aaa");
        let manifest = ReleaseSetManifest {
            schema: RELEASE_SET_SCHEMA.to_string(),
            components: vec![PinnedReleaseAsset::release_set_entry(
                "fixture",
                &planned,
                Some("1.2.3".to_string()),
            )],
        };
        let json = serde_json::to_string(&manifest).expect("serialize manifest");
        let parsed = ReleaseSetManifest::parse_json(&json).expect("emitted manifest parses");
        let pin = PinnedReleaseAsset::from_release_set_entry(&parsed.components[0])
            .expect("entry pins a release asset");

        assert_eq!(pin.tag, "v1.2.3");
        assert_eq!(pin.version.as_deref(), Some("1.2.3"));
        pin.verify("fixture", &planned)
            .expect("the planned asset satisfies its own pin");

        let republished = pin
            .verify("fixture", &asset("v1.2.3", "bbb"))
            .expect_err("replaced bytes under the same tag must be refused");
        assert!(republished
            .message
            .contains("no longer matches the release set"));
        assert!(pin.verify("fixture", &asset("v1.2.4", "aaa")).is_err());
    }

    /// A pin overrides "latest": the release plan reuses the pinned tag's
    /// asset without consulting the repository's newest release.
    #[test]
    fn pinned_component_plans_the_pinned_release_tag() {
        let component = homeboy_core::component::Component {
            id: "fixture".to_string(),
            remote_url: Some("https://github.com/acme/fixture".to_string()),
            build_artifact: Some("fixture.zip".to_string()),
            ..Default::default()
        };
        let mut config = DeployConfig::default();
        config.pinned_release_assets.insert(
            "fixture".to_string(),
            PinnedReleaseAsset {
                tag: "v1.2.3".to_string(),
                version: Some("1.2.3".to_string()),
                name: "fixture.zip".to_string(),
                sha256: "aaa".to_string(),
            },
        );

        let ReleaseArtifactPlan::Reuse { tag, url } =
            release_artifact_plan(&component, &config, false, false)
        else {
            panic!("a pinned component reuses its pinned release asset");
        };
        assert_eq!(tag, "v1.2.3");
        assert!(url.ends_with("/v1.2.3/fixture.zip"), "{url}");
    }
}
