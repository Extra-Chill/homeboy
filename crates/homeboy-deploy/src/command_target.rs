use std::collections::HashMap;

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};

use crate::orchestration_ref_checkout::unsupported_command_source;
use crate::orchestration_tag_checkout::{deploy_tag_for_version, latest_default_deploy_tag};
use crate::types::DeployConfig;

pub(super) struct CommandTarget {
    pub(super) tag: String,
    pub(super) version: String,
}

pub(super) type CommandTargets = HashMap<String, CommandTarget>;

/// Resolve once so selection, previews and apply all use the same release.
pub(super) fn resolve_targets(
    components: &[Component],
    config: &DeployConfig,
) -> Result<CommandTargets> {
    components
        .iter()
        .filter(|component| {
            component.deploy_config().is_command_deploy()
                && (config.component_ids.is_empty() || config.component_ids.contains(&component.id))
        })
        .map(|component| Ok((component.id.clone(), resolve_target(component, config)?)))
        .collect()
}

fn resolve_target(component: &Component, config: &DeployConfig) -> Result<CommandTarget> {
    let invalid = |field, reason| {
        Error::validation_invalid_argument(
            field,
            format!("Command deploy for '{}': {reason}", component.id),
            None,
            None,
        )
    };
    if config.requested_ref_for(&component.id).is_some() {
        return Err(unsupported_command_source(component));
    }
    if config.head && !config.check {
        return Err(invalid("head", "--head does not select a release"));
    }
    if component
        .deploy_config()
        .command_deploy
        .is_none_or(|command| command.apply.trim().is_empty())
    {
        return Err(invalid(
            "command_deploy.apply",
            "a non-empty apply command is required",
        ));
    }
    if let Some(version) = config.expected_version.as_deref() {
        let version = version.trim_start_matches('v');
        semver::Version::parse(version)
            .map_err(|_| invalid("version", "--version must be a semantic version"))?;
        return Ok(CommandTarget {
            tag: deploy_tag_for_version(component, version)?,
            version: version.to_string(),
        });
    }
    let tag = latest_default_deploy_tag(component)?.ok_or_else(|| {
        invalid(
            "version",
            "no release tag found; publish a release or specify --version",
        )
    })?;
    let version =
        homeboy_version::component_release_tag_version(component, &tag)?.ok_or_else(|| {
            invalid(
                "version",
                "the selected release tag does not name a semantic version",
            )
        })?;
    Ok(CommandTarget { tag, version })
}
