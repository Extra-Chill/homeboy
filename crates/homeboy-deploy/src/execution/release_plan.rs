use homeboy_core::component::Component;
use homeboy_core::error::Error;
use homeboy_version as release;

use super::super::orchestration_tag_checkout::{deploy_tag_for_version, latest_default_deploy_tag};
use super::super::types::DeployConfig;
use homeboy_core::git::release_download;

pub(crate) enum ReleaseArtifactPlan {
    Reuse { url: String, tag: String },
    LocalBuild { reason: String },
}

pub(crate) fn release_artifact_plan(
    component: &Component,
    config: &DeployConfig,
    is_git_deploy: bool,
    is_file_deploy: bool,
) -> ReleaseArtifactPlan {
    if component.deploy_config().is_command_deploy() {
        return local_release_artifact_plan("component uses deploy_strategy 'command'");
    }
    if is_git_deploy {
        return local_release_artifact_plan("component uses deploy_strategy 'git'");
    }
    if is_file_deploy {
        return local_release_artifact_plan("component uses deploy_strategy 'file'");
    }
    if config.head {
        return local_release_artifact_plan("--head deploys the current checkout");
    }
    // Checked before `--ref` so an explicit local tag build always wins, and so
    // it stays the documented escape hatch when a release tag has no reusable
    // asset (#12215).
    if config.tagged {
        return local_release_artifact_plan("--tagged forces a local tag build");
    }
    if config.skip_build
        && config.expected_version.is_none()
        && config.requested_ref_for(&component.id).is_none()
    {
        return local_release_artifact_plan("build is skipped by caller");
    }
    let Some(github) = release_repository(component, config) else {
        return local_release_artifact_plan(
            "component has no GitHub repository for release asset lookup",
        );
    };
    let Some(artifact_name) = release_download::resolve_artifact_name(component) else {
        return local_release_artifact_plan(
            "component has no build_artifact filename for release asset lookup",
        );
    };
    // An exact `--ref` addresses one specific commit, but generated release
    // bytes are not necessarily reproducible from the tagged source alone, so
    // exact Git identity does not imply exact package identity. When the ref
    // names a release, the canonical asset for that release *is* the artifact;
    // rebuilding it locally is what shipped bytes that then read back as
    // `remote_modified` against the release package (#12215).
    //
    // The discrimination is the component's own tag namespace, so this stays a
    // pure, network-free plan: a ref outside that namespace (branch, raw SHA,
    // foreign tag) is not a release ref and still builds locally.
    let tag = match config.requested_ref_for(&component.id) {
        Some(requested_ref) => {
            match release::component_release_tag_version(component, requested_ref) {
                Ok(Some(_)) => requested_ref.to_string(),
                _ => {
                    return local_release_artifact_plan(format!(
                        "--ref '{requested_ref}' is not a release tag for this component"
                    ))
                }
            }
        }
        None => {
            let Some(tag) = deploy_release_tag(component, config) else {
                return local_release_artifact_plan(
                    "no version tag found for release asset lookup",
                );
            };
            tag
        }
    };

    ReleaseArtifactPlan::Reuse {
        url: github.release_artifact_url(&tag, &artifact_name),
        tag,
    }
}

fn release_repository(
    component: &Component,
    config: &DeployConfig,
) -> Option<release_download::GitHubRepo> {
    // Path-attached components may only have a repository's origin, not a
    // standalone registry record carrying remote_url. An explicit URL wins.
    let url = component.remote_url.clone().or_else(|| {
        config.expected_version.as_ref()?;
        homeboy_core::git::remote_origin_url(std::path::Path::new(&component.local_path))
    })?;
    release_download::parse_github_url(&url)
}

pub(crate) const UNBOUND_ARTIFACT: &str =
    "local build output rejected: no durable provenance binds existing bytes to the requested version/ref";

pub(crate) fn rejects_unbound_artifact(config: &DeployConfig, component: &Component) -> bool {
    config.skip_build
        && config.prepared_artifact.is_none()
        && (config.expected_version.is_some() || config.requested_ref_for(&component.id).is_some())
}

fn local_release_artifact_plan(reason: impl Into<String>) -> ReleaseArtifactPlan {
    ReleaseArtifactPlan::LocalBuild {
        reason: reason.into(),
    }
}

#[cfg(test)]
pub(super) fn should_try_download_release_artifact(
    component: &Component,
    config: &DeployConfig,
    is_git_deploy: bool,
    is_file_deploy: bool,
) -> bool {
    matches!(
        release_artifact_plan(component, config, is_git_deploy, is_file_deploy),
        ReleaseArtifactPlan::Reuse { .. }
    )
}

pub(crate) fn resolve_planned_release_artifact(
    component: &Component,
    config: &DeployConfig,
    tag: &str,
    store: &mut release_download::ReleaseArtifactStore,
) -> std::result::Result<release_download::ReleaseArtifactLease, Error> {
    let github = release_repository(component, config).ok_or_else(|| {
        Error::invalid_argument_for(
            "component.remote_url",
            "component has no GitHub repository for release asset lookup",
            component.id.as_str(),
        )
    })?;
    let artifact_name = release_download::resolve_artifact_name(component).ok_or_else(|| {
        Error::invalid_argument_for(
            "component.build_artifact",
            "component has no build_artifact filename",
            component.id.as_str(),
        )
    })?;
    store
        .resolve(&github, &component.github, tag, &artifact_name)
        .map_err(|error| release_asset_download_error(component, tag, &artifact_name, error))
}

/// Wrap a release-asset download failure without discarding it.
///
/// The download error is already structured — it carries a code, and details
/// such as the HTTP status that explains *why* the asset could not be fetched.
/// Rendering all of that into one sentence (#11135) made release-asset failures
/// unclassifiable by anything downstream, so instead the code and details are
/// carried through verbatim, the original is attached as the source, and the
/// fail-closed policy statement becomes a hint rather than message prose.
fn release_asset_download_error(
    component: &Component,
    tag: &str,
    artifact_name: &str,
    error: Error,
) -> Error {
    let message = format!(
        "artifact source release_asset failed for '{}' tag {} artifact '{}': {}",
        component.id, tag, artifact_name, error.message
    );
    let mut converted = Error::new(error.code, message, error.details.clone());
    converted.hints = error.hints.clone();
    converted.retryable = error.retryable;
    if let Some(details) = converted.details.as_object_mut() {
        details.insert(
            "artifact_candidates".to_string(),
            serde_json::json!([
                format!(
                    "release_asset rejected: {tag}/{artifact_name}: {}",
                    error.message
                ),
                "local build output rejected: no fallback from a selected release asset",
            ]),
        );
    }
    converted.with_source(error).with_hint(
        "Refusing to fall back to local_build; use --tagged to request an explicit local tag build.",
    )
}

fn deploy_release_tag(component: &Component, config: &DeployConfig) -> Option<String> {
    // A release-set pin names the exact release; never re-resolve "latest".
    if let Some(pin) = config.pinned_release_asset(&component.id) {
        return Some(pin.tag.clone());
    }
    if let Some(version) = config.expected_version.as_deref() {
        return deploy_tag_for_version(component, version).ok();
    }

    // Shared with `orchestration::modes::latest_deploy_tag` so "what tag
    // would a default deploy select" cannot drift from "what tag its
    // release asset comes from" again (#14813). A network/git failure here
    // is treated the same as "no tag found": this call decides whether to
    // reuse a release asset, and any failure to answer that just means fall
    // back to a local build, not fail the deploy outright.
    latest_default_deploy_tag(component).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::release_asset_download_error;
    use homeboy_core::component::Component;
    use homeboy_core::error::{Error, ErrorCode};

    /// #11135: the wrapper fails closed (no local_build fallback) while
    /// keeping the download failure's code, details and causal chain
    /// machine-readable.
    #[test]
    fn release_asset_download_error_fails_closed_and_preserves_classification() {
        let component = Component {
            id: "example".to_string(),
            ..Component::default()
        };

        let error = release_asset_download_error(
            &component,
            "v1.2.3",
            "example.zip",
            Error::internal_io(
                "HTTP 404".to_string(),
                Some("download release artifact".to_string()),
            ),
        );

        assert!(error
            .message
            .contains("artifact source release_asset failed"));
        assert!(error.hints.iter().any(|hint| hint
            .message
            .contains("Refusing to fall back to local_build")));
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message.contains("use --tagged")));
        assert_eq!(error.code, ErrorCode::InternalIoError);
        assert_eq!(
            error.details.get("error").and_then(|value| value.as_str()),
            Some("HTTP 404")
        );
        assert_eq!(
            error
                .details
                .get("context")
                .and_then(|value| value.as_str()),
            Some("download release artifact")
        );
        assert!(
            std::error::Error::source(&error).is_some(),
            "the originating download error stays reachable as the source"
        );
    }

    /// A full disk during the download must stay a storage-exhaustion failure
    /// after wrapping; the `String` channel turned it into an ordinary sentence.
    #[test]
    fn release_asset_download_error_keeps_storage_exhaustion_distinguishable() {
        let component = Component {
            id: "example".to_string(),
            ..Component::default()
        };

        let error = release_asset_download_error(
            &component,
            "v1.2.3",
            "example.zip",
            Error::storage_exhausted("No space left on device", None),
        );

        assert!(error.is_storage_exhausted(), "{error:?}");
        assert_eq!(error.retryable, Some(false));
    }
}
