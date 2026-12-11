//! Pin a planned deploy selection as a `homeboy/release-set/v1` manifest.
//!
//! A checkout-less `--outdated` plan selects each component's latest release
//! asset. Emitting that selection with the exact asset bytes lets a caller gate
//! the plan and then deploy exactly it with `--release-set`, instead of letting
//! the live run re-resolve "latest".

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
    if !config.dry_run {
        return Err(emit_error(
            "a release set can only be emitted from a --dry-run plan",
        ));
    }
    if plan.summary.failed > 0 {
        return Err(emit_error(
            "the plan reported failures; refusing to pin a partial selection",
        ));
    }
    let project = homeboy_core::project::load(project_id)?;
    let preview_packages = super::release_source::previews_release_packages(&project, config);
    let mut store = ReleaseArtifactStore::default();
    let mut components = Vec::with_capacity(plan.results.len());
    for row in plan.results.iter().filter(|row| row.status != "current") {
        if row.artifact_source != Some(DeployArtifactSource::ReleaseAsset) {
            return Err(emit_error(format!(
                "component '{}' would not deploy a release asset; only release-asset deploys can be pinned",
                row.id
            )));
        }
        let mut component = super::planning::resolve_project_component(
            &project,
            &row.id,
            None,
            config.prepared_projection.as_ref(),
        )?;
        if super::release_source::deploys_from_release(&project, config) {
            component.build_artifact = homeboy_core::component::resolve_artifact(&component)?;
            super::release_source::bind_release_sources(std::slice::from_mut(&mut component))?;
        }
        let ReleaseArtifactPlan::Reuse { url, tag } = release_artifact_plan(
            &component,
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
        let artifact = resolve_planned_release_artifact(&component, config, &tag, &mut store)?;
        if preview_digest.is_some_and(|digest| digest != artifact.sha256) {
            return Err(emit_error(format!(
                "component '{}' release bytes changed while pinning",
                row.id
            )));
        }
        let version = homeboy_version::component_release_tag_version(&component, &tag)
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
