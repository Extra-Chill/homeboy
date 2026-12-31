use super::write_source_metadata;
use super::{read_source_revision, read_source_url};
use crate::extension::catalog::read_manifest_json;
use homeboy_core::error::{Error, Result};
use homeboy_core::extension::catalog::is_extension_linked;
use homeboy_core::git;
use homeboy_core::paths;
use std::path::Path;

use homeboy_extension_contract::source_metadata_repair::SourceMetadataRepair;

#[derive(Debug)]
pub struct SourceMetadataResolution {
    pub url: String,
    pub(crate) repair: Option<SourceMetadataRepair>,
}

/// Resolve extension source provenance without repairing metadata on disk.
///
/// This is suitable for reporting and remote materialization paths where merely
/// inspecting installed extensions must not modify local state.
pub fn resolve_source_url_read_only(extension_id: &str) -> Result<String> {
    resolve_source_url_at(extension_id, &paths::extension(extension_id)?)
}

pub(super) fn resolve_source_url_at(extension_id: &str, extension_dir: &Path) -> Result<String> {
    manifest_source_url(extension_id, extension_dir)?
        .or_else(|| read_source_url(extension_dir).and_then(normalize_source_url))
        .or_else(|| {
            extension_dir
                .is_symlink()
                .then(|| git::remote_origin_url(extension_dir))
                .flatten()
                .and_then(normalize_source_url)
        })
        .ok_or_else(|| missing_source_url_error(extension_id, extension_dir))
}

pub fn resolve_source_url(extension_id: &str) -> Result<SourceMetadataResolution> {
    let extension_dir = paths::extension(extension_id)?;
    let metadata_url = read_source_url(&extension_dir);
    let manifest_source_url = manifest_source_url(extension_id, &extension_dir)?;

    if let Some(source_url) = manifest_source_url {
        // A manifest can redirect updates to a different repository. Preserve
        // the recorded origin of the installed revision until replacement.
        let repair = if metadata_url.is_none() {
            write_source_metadata(
                &extension_dir,
                &source_url,
                read_source_revision(extension_id),
            );
            Some(SourceMetadataRepair {
                source_url: source_url.clone(),
                reason: "restored .source-url from manifest source_url".to_string(),
                repair_command: repair_command(extension_id, &source_url),
            })
        } else {
            None
        };

        return Ok(SourceMetadataResolution {
            url: source_url,
            repair,
        });
    }

    if let Some(source_url) = metadata_url {
        return Ok(SourceMetadataResolution {
            url: source_url,
            repair: None,
        });
    }

    if is_extension_linked(extension_id) {
        if let Some(source_url) =
            git::remote_origin_url(&extension_dir).and_then(normalize_source_url)
        {
            return Ok(SourceMetadataResolution {
                url: source_url,
                repair: None,
            });
        }
    }

    Err(missing_source_url_error(extension_id, &extension_dir))
}

// Read provenance without requiring the running Homeboy to load the extension.
fn manifest_source_url(extension_id: &str, extension_dir: &Path) -> Result<Option<String>> {
    let manifest = read_manifest_json(extension_id, extension_dir)?;
    Ok(manifest["source_url"]
        .as_str()
        .and_then(normalize_source_url))
}

fn normalize_source_url(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn missing_source_url_error(extension_id: &str, extension_path: &Path) -> Error {
    Error::validation_invalid_argument(
        "extension_id",
        format!(
            "Extension '{}' has no source_url or .source-url metadata, so Homeboy cannot determine where to update it from.",
            extension_id
        ),
        Some(extension_id.to_string()),
        None,
    )
    .with_hint(format!(
        "Repair by reinstalling from the original source: homeboy extension install <url> --id {}",
        extension_id
    ))
    .with_hint(format!("Installed extension path: {}", extension_path.display()))
}

fn repair_command(extension_id: &str, source_url: &str) -> String {
    format!(
        "homeboy extension install {} --id {}",
        source_url, extension_id
    )
}
