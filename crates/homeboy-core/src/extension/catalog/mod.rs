use crate::config;
use crate::error::{Error, ErrorCode, Result};
use crate::extension::root_manifest::ExtensionRootManifest;
use crate::output::MergeOutput;
use crate::paths;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use homeboy_error::{ActionSafety, ExecutableAction};
use homeboy_extension_contract::{
    core_compat::{
        core_incompatible_error, evaluate_core_compatibility_for_version, installed_homeboy_version,
    },
    ExtensionManifest,
};

mod api;
mod manifest;

pub use api::{capability_provider_ids, list_api, readiness_api_batch};
pub(crate) use api::{resolve_api, snapshot_api, validate_operation_request};
pub use manifest::{structured_sidecar_schema_version, structured_sidecars};

pub const EXTENSION_RELINK_ACTION_ID: &str = "extension.relink";
pub const EXTENSION_UNINSTALL_ACTION_ID: &str = "extension.uninstall";

/// Exact lifecycle actions for repairing a dangling extension registration.
pub fn broken_extension_link_repair_actions(id: &str) -> Vec<ExecutableAction> {
    vec![
        ExecutableAction::new(
            EXTENSION_RELINK_ACTION_ID,
            format!("Relink extension '{id}'"),
            "homeboy",
            ["extension", "relink", id, "<path>"],
            ActionSafety::Mutating,
        ),
        ExecutableAction::new(
            EXTENSION_UNINSTALL_ACTION_ID,
            format!("Remove stale extension registration '{id}'"),
            "homeboy",
            ["extension", "uninstall", id],
            ActionSafety::Mutating,
        ),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenExtensionLink {
    pub id: String,
    pub path: PathBuf,
    pub target: PathBuf,
}

/// A safe, machine-readable explanation for an installed extension that cannot
/// be loaded. Manifest values are intentionally never included in this shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionManifestFailure {
    pub id: String,
    pub path: PathBuf,
    pub manifest_path: PathBuf,
    pub category: String,
    pub diagnostic: String,
    pub symlink_target: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum DiscoveredExtension {
    Valid(Box<ExtensionManifest>),
    Invalid(ExtensionManifestFailure),
}

/// Load one installed extension manifest below an already-resolved config root.
///
/// This is the rooted primitive [`load_extension`] delegates to (#7505). Both
/// the broken-link probe and the manifest read resolve from the SAME root, so a
/// caller reading an injected home can never pair an injected manifest with an
/// ambient link diagnosis.
pub fn load_extension_in_root(config_root: &Path, id: &str) -> Result<ExtensionManifest> {
    if let Some(link) = broken_extension_link_in_root(config_root, id) {
        return Err(broken_extension_error(&link));
    }

    let extension_dir = paths::extension_in_root(config_root, id);
    load_extension_at(id, &extension_dir)
}

/// Ambient sibling of [`load_extension_in_root`]: resolves the process config
/// root once and delegates.
pub fn load_extension(id: &str) -> Result<ExtensionManifest> {
    load_extension_in_root(&paths::homeboy()?, id)
}

/// Load one extension manifest from an already-resolved extension directory.
pub fn load_extension_from_dir(extension_dir: &Path) -> Result<ExtensionManifest> {
    let id = extension_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::internal_io("Extension path has no file name".to_string(), None))?;
    load_extension_at(id, extension_dir)
}

/// Load a manifest from an injected config root when one is supplied, and from
/// the ambient process root otherwise.
///
/// `None` means "this whole resolution is ambient"; `Some(root)` means "this
/// whole resolution is rooted". It exists so a resolver that reads several
/// manifests carries ONE boundary decision for all of them instead of
/// interleaving rooted and ambient reads — the half-injected split #7505 exists
/// to prevent. It is never a per-read choice.
pub(crate) fn load_extension_in_optional_root(
    config_root: Option<&Path>,
    id: &str,
) -> Result<ExtensionManifest> {
    match config_root {
        Some(config_root) => load_extension_in_root(config_root, id),
        None => load_extension(id),
    }
}

/// Every loadable installed extension. An unresolvable config root yields an
/// empty list rather than an error.
pub fn load_all_extensions() -> Result<Vec<ExtensionManifest>> {
    Ok(discover_extensions()
        .into_iter()
        .filter_map(|extension| match extension {
            DiscoveredExtension::Valid(manifest) => Some(*manifest),
            DiscoveredExtension::Invalid(_) => None,
        })
        .collect())
}

/// Discover every installed extension directory, including manifests that are
/// malformed or incompatible with this Homeboy version.
pub fn discover_extensions() -> Vec<DiscoveredExtension> {
    discover_extensions_for_upgrade(None)
}

/// Inspect manifests against the controller version selected for an upgrade.
pub fn discover_extensions_for_version(version: &str) -> Vec<DiscoveredExtension> {
    discover_extensions_for_upgrade(Some(version))
}

fn discover_extensions_for_upgrade(candidate_version: Option<&str>) -> Vec<DiscoveredExtension> {
    let Ok(extensions_dir) = paths::extensions() else {
        return Vec::new();
    };

    discover_extensions_at(&extensions_dir, candidate_version).unwrap_or_default()
}

/// The installed extensions notification admission and delivery match against.
/// Manifests that fail to load are kept as diagnostics rather than failing the
/// whole catalog, so one broken extension cannot block every transport.
pub(crate) struct NotificationCatalog {
    pub root: PathBuf,
    pub manifests: Vec<ExtensionManifest>,
    pub invalid: Vec<String>,
}

impl NotificationCatalog {
    /// The unique installed transport for `id`. When none matches, the error
    /// names the catalog state that explains why: manifests that failed to
    /// load, an empty catalog, or a catalog with no transports.
    pub(crate) fn declared_transport(
        &self,
        id: &str,
    ) -> Result<(
        &ExtensionManifest,
        &homeboy_extension_contract::NotificationTransportConfig,
    )> {
        crate::notify::declared_transport(&self.manifests, id).map_err(|error| {
            let diagnostic = if !self.invalid.is_empty() {
                format!(
                    "notification transport `{id}` was not found; extension manifests failed to load: {}",
                    self.invalid.join("; ")
                )
            } else if self.manifests.is_empty() {
                "catalog is empty; no installed extension manifests were found".to_string()
            } else if self
                .manifests
                .iter()
                .all(|manifest| manifest.notification_transports.is_empty())
            {
                "catalog loaded successfully but declares no notification transports".to_string()
            } else {
                return error;
            };
            notification_catalog_error(Some(&self.root), &diagnostic)
        })
    }
}

/// Load the notification catalog. An unresolvable or unreadable catalog root
/// is an error; individual broken manifests are recorded in `invalid`.
pub(crate) fn load_notification_catalog() -> Result<NotificationCatalog> {
    let root = paths::extensions().map_err(|error| {
        notification_catalog_error(
            None,
            &format!("cannot resolve catalog root: {}", error.message),
        )
    })?;
    let discovered = discover_extensions_at(&root, None)
        .map_err(|error| notification_catalog_error(Some(&root), &error.to_string()))?;
    let mut manifests = Vec::new();
    let mut invalid = Vec::new();
    for extension in discovered {
        match extension {
            DiscoveredExtension::Valid(manifest) => manifests.push(*manifest),
            DiscoveredExtension::Invalid(failure) => invalid.push(format!(
                "{}: {} ({})",
                failure.manifest_path.display(),
                failure.diagnostic,
                failure.category
            )),
        }
    }
    Ok(NotificationCatalog {
        root,
        manifests,
        invalid,
    })
}

pub(crate) fn notification_catalog_error(root: Option<&Path>, diagnostic: &str) -> Error {
    let root = root.map(|path| path.display().to_string());
    Error::new(
        ErrorCode::ConfigInvalidValue,
        format!(
            "Notification extension catalog at {}: {diagnostic}",
            root.as_deref().unwrap_or("<unresolved>")
        ),
        serde_json::json!({"catalog_root": root, "load_error": diagnostic}),
    )
}

fn discover_extensions_at(
    extensions_dir: &Path,
    candidate_version: Option<&str>,
) -> std::io::Result<Vec<DiscoveredExtension>> {
    let entries = match std::fs::read_dir(extensions_dir) {
        Ok(entries) => entries,
        // A fresh home has no installed extensions yet.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let entries = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let shared_asset_roots = declared_shared_asset_roots(&entries);
    let mut extensions = entries
        .into_iter()
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| shared_asset_roots.contains(name))
        })
        .filter_map(|path| discover_extension_entry(path, candidate_version))
        .collect::<Vec<_>>();
    extensions
        .sort_by(|left, right| discovered_extension_id(left).cmp(discovered_extension_id(right)));
    Ok(extensions)
}

/// Shared assets live beside installed extensions but are declared by a source
/// root, not extension manifests. Copied installs retain that declaration in
/// their private metadata; linked installs retain it at their resolved source.
fn declared_shared_asset_roots(entries: &[PathBuf]) -> BTreeSet<std::ffi::OsString> {
    entries
        .iter()
        .flat_map(|entry| shared_asset_manifest_paths(entry))
        .flat_map(|manifest| shared_asset_roots_from_manifest(&manifest))
        .collect()
}

fn shared_asset_manifest_paths(entry: &Path) -> Vec<PathBuf> {
    let mut manifests = vec![entry.join(".homeboy-extension-root.json")];
    if std::fs::symlink_metadata(entry).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        if let Ok(resolved) = std::fs::canonicalize(entry) {
            if let Some(source_root) = resolved.parent() {
                manifests.push(source_root.join("homeboy-extension-root.json"));
            }
        }
    }
    manifests
}

fn shared_asset_roots_from_manifest(manifest: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_to_string(manifest)
        .ok()
        .and_then(|raw| serde_json::from_str::<ExtensionRootManifest>(&raw).ok())
        .into_iter()
        .flat_map(|manifest| manifest.shared_assets)
        .filter_map(|asset| {
            let asset = asset.path();
            let path = Path::new(&asset);
            path.components()
                .next()
                .and_then(|component| match component {
                    std::path::Component::Normal(root) => Some(root.to_os_string()),
                    _ => None,
                })
        })
        .collect()
}

fn discover_extension_entry(
    path: PathBuf,
    candidate_version: Option<&str>,
) -> Option<DiscoveredExtension> {
    let id = path.file_name()?.to_string_lossy().to_string();
    // Dot-prefixed entries are metadata or updater scratch dirs, never extensions.
    if id.starts_with('.') {
        return None;
    }
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if metadata.file_type().is_symlink() && !path.exists() {
        let target = std::fs::read_link(&path).ok();
        return Some(DiscoveredExtension::Invalid(ExtensionManifestFailure {
            manifest_path: path.join(format!("{id}.json")),
            id,
            path,
            category: "target_missing".into(),
            diagnostic: "The linked extension target does not exist.".into(),
            symlink_target: target,
        }));
    }
    if !path.is_dir() {
        return None;
    }

    Some(match read_manifest(&id, &path, candidate_version) {
        Ok(manifest) => DiscoveredExtension::Valid(Box::new(manifest)),
        Err(error) => DiscoveredExtension::Invalid(ExtensionManifestFailure {
            manifest_path: path.join(format!("{id}.json")),
            id,
            path,
            category: error.details["category"]
                .as_str()
                .unwrap_or("manifest_compatibility_invalid")
                .into(),
            diagnostic: error.details["diagnostic"]
                .as_str()
                .unwrap_or(&error.message)
                .into(),
            symlink_target: None,
        }),
    })
}

fn discovered_extension_id(extension: &DiscoveredExtension) -> &str {
    match extension {
        DiscoveredExtension::Valid(manifest) => &manifest.id,
        DiscoveredExtension::Invalid(failure) => &failure.id,
    }
}

pub(crate) fn load_extension_at(id: &str, extension_dir: &Path) -> Result<ExtensionManifest> {
    read_manifest(id, extension_dir, None)
}

fn manifest_error(id: &str, extension_dir: &Path, category: &str, diagnostic: &str) -> Error {
    let manifest_path = extension_dir.join(format!("{id}.json"));
    Error::new(
        ErrorCode::ConfigInvalidValue,
        format!("Extension '{id}' has an invalid manifest: {diagnostic}"),
        serde_json::json!({
            "id": id,
            "path": extension_dir,
            "manifest_path": manifest_path,
            "category": category,
            "diagnostic": diagnostic,
        }),
    )
    .with_hint(format!(
        "Repair the manifest at {} and run homeboy extension show {id} again.",
        manifest_path.display()
    ))
}

// Discovery uses the safe diagnostic; direct load errors include the parser's reason.
fn manifest_parse_error(
    id: &str,
    extension_dir: &Path,
    category: &str,
    diagnostic: &str,
    reason: serde_json::Error,
) -> Error {
    let mut error = manifest_error(id, extension_dir, category, diagnostic);
    error.message = format!(
        "Homeboy {} could not read the manifest for extension '{id}': {reason}. The extension may need a newer Homeboy.",
        installed_homeboy_version()
    );
    error
}

pub(crate) fn read_manifest_json(id: &str, extension_dir: &Path) -> Result<serde_json::Value> {
    let manifest_path = extension_dir.join(format!("{id}.json"));
    let content = std::fs::read_to_string(&manifest_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            manifest_error(
                id,
                extension_dir,
                "manifest_missing",
                "The extension manifest is missing.",
            )
        } else {
            manifest_error(
                id,
                extension_dir,
                "manifest_unreadable",
                "The extension manifest could not be read.",
            )
        }
    })?;
    serde_json::from_str(&content).map_err(|reason| {
        manifest_parse_error(
            id,
            extension_dir,
            "manifest_json_malformed",
            "The extension manifest contains malformed JSON.",
            reason,
        )
    })
}

/// The declaration is checked before the running schema is asked to parse the manifest.
fn read_manifest(
    id: &str,
    extension_dir: &Path,
    candidate_version: Option<&str>,
) -> Result<ExtensionManifest> {
    let value = read_manifest_json(id, extension_dir)?;
    let running_version = installed_homeboy_version();
    let version = candidate_version.unwrap_or(&running_version);
    let constraint = value["requires"]["homeboy"].as_str();
    let mut report = evaluate_core_compatibility_for_version(constraint, None, version)?;
    if report.status == "incompatible" {
        let category = "controller_version_incompatible";
        if let Some(candidate) = candidate_version {
            let requirement = report.requires_homeboy.as_deref().unwrap_or_default();
            return Err(manifest_error(
                id,
                extension_dir,
                category,
                &format!("requires homeboy {requirement} but selected controller is {candidate}"),
            ));
        }
        report.source_revision = super::lifecycle::read_source_revision_at(extension_dir);
        let mut error = core_incompatible_error("extension", id, report);
        error.details["category"] = category.into();
        return Err(error);
    }
    // A satisfied declaration can vouch for new fields only if the running
    // binary is outside its supported range. Other parse errors still block.
    let schema_may_be_newer = candidate_version.is_some()
        && report.status == "compatible"
        && evaluate_core_compatibility_for_version(constraint, None, &running_version)?.status
            == "incompatible";
    let mut manifest: ExtensionManifest = serde_json::from_value(value).map_err(|reason| {
        let category = if schema_may_be_newer && reason.to_string().starts_with("unknown field ") {
            "manifest_schema_deferred"
        } else {
            "manifest_deserialize_incompatible"
        };
        manifest_parse_error(
            id,
            extension_dir,
            category,
            "The extension manifest does not match the supported schema.",
            reason,
        )
    })?;
    manifest.id = id.to_string();
    manifest.validate_notification_transports().map_err(|_| {
        manifest_error(
            id,
            extension_dir,
            "manifest_validation_incompatible",
            "The extension manifest contains unsupported configuration.",
        )
    })?;
    manifest.extension_path = Some(extension_dir.to_string_lossy().to_string());
    Ok(manifest)
}

fn broken_extension_link_in_root(config_root: &Path, id: &str) -> Option<BrokenExtensionLink> {
    broken_extension_link_at(&paths::extension_in_root(config_root, id), id)
}

/// The link diagnosis for an already-resolved extension directory path.
fn broken_extension_link_at(path: &Path, id: &str) -> Option<BrokenExtensionLink> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_symlink() || path.exists() {
        return None;
    }

    Some(BrokenExtensionLink {
        id: id.to_string(),
        target: std::fs::read_link(path).ok()?,
        path: path.to_path_buf(),
    })
}

fn broken_extension_error(link: &BrokenExtensionLink) -> Error {
    let error = Error::new(
        ErrorCode::ExtensionNotFound,
        format!(
            "Extension '{}' is linked but its target is missing",
            link.id
        ),
        serde_json::json!({
            "id": link.id,
            "error": "target_missing",
            "path": link.path.to_string_lossy(),
            "target": link.target.to_string_lossy(),
        }),
    )
    .with_hint(format!(
        "Relink it with `homeboy extension relink {} <path>` or remove the stale registration with `homeboy extension uninstall {}`.",
        link.id, link.id
    ));

    broken_extension_link_repair_actions(&link.id)
        .into_iter()
        .fold(error, Error::with_action)
}

/// Whether an extension exposes `tool` as its CLI entrypoint.
fn provides_tool(manifest: &ExtensionManifest, tool: &str) -> bool {
    manifest.cli.as_ref().is_some_and(|c| c.tool == tool)
}

pub fn find_extension_by_tool(tool: &str) -> Option<ExtensionManifest> {
    load_all_extensions()
        .ok()?
        .into_iter()
        .find(|m| provides_tool(m, tool))
}

pub fn extension_path(id: &str) -> PathBuf {
    paths::extension(id).unwrap_or_else(|_| PathBuf::from(id))
}

pub fn available_extension_ids() -> Vec<String> {
    config::list_ids::<ExtensionManifest>().unwrap_or_default()
}

pub fn merge(id: Option<&str>, json_spec: &str, replace_fields: &[String]) -> Result<MergeOutput> {
    config::merge::<ExtensionManifest>(id, json_spec, replace_fields)
}

/// Check if a extension is a symlink (linked, not installed) below an
/// already-resolved config root.
pub fn is_extension_linked_in_root(config_root: &Path, extension_id: &str) -> bool {
    path_is_symlink(&paths::extension_in_root(config_root, extension_id))
}

/// Check if a extension is a symlink (linked, not installed).
pub fn is_extension_linked(extension_id: &str) -> bool {
    paths::extension(extension_id)
        .map(|path| path_is_symlink(&path))
        .unwrap_or(false)
}

fn path_is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_directory_loading_is_canonical_and_path_authoritative() {
        crate::test_support::with_isolated_home(|home| {
            let ambient_dir = home.path().join(".config/homeboy/extensions/fixture");
            std::fs::create_dir_all(&ambient_dir).unwrap();
            std::fs::write(
                ambient_dir.join("fixture.json"),
                r#"{"name":"Ambient","version":"1.0.0"}"#,
            )
            .unwrap();

            let explicit_root = tempfile::TempDir::new().unwrap();
            let explicit_dir = explicit_root.path().join("fixture");
            std::fs::create_dir_all(&explicit_dir).unwrap();
            let manifest_path = explicit_dir.join("fixture.json");
            std::fs::write(&manifest_path, r#"{"name":"Explicit","version":"2.0.0"}"#).unwrap();

            let manifest = load_extension_from_dir(&explicit_dir).unwrap();
            assert_eq!(manifest.id, "fixture");
            assert_eq!(manifest.name, "Explicit");
            assert_eq!(manifest.version, "2.0.0");
            assert_eq!(manifest.extension_path.as_deref(), explicit_dir.to_str());

            std::fs::write(&manifest_path, "{not json").unwrap();
            let error = load_extension_from_dir(&explicit_dir).unwrap_err();
            assert_eq!(error.details["category"], "manifest_json_malformed");
        });
    }

    #[test]
    fn discovery_skips_dot_prefixed_update_scratch_dirs() {
        crate::test_support::with_isolated_home(|_| {
            let extensions = paths::extensions().unwrap();
            let valid_dir = extensions.join("valid");
            std::fs::create_dir_all(&valid_dir).unwrap();
            std::fs::write(
                valid_dir.join("valid.json"),
                r#"{"name":"Valid","version":"1.0.0"}"#,
            )
            .unwrap();
            std::fs::create_dir_all(extensions.join(".update-clone-tmp-valid")).unwrap();

            let discovered = discover_extensions();
            assert_eq!(discovered.len(), 1);
            let DiscoveredExtension::Valid(manifest) = &discovered[0] else {
                panic!("only the valid extension must be discovered");
            };
            assert_eq!(manifest.id, "valid");
        });
    }

    #[test]
    fn discovery_reports_malformed_json_without_manifest_contents() {
        crate::test_support::with_isolated_home(|_| {
            let extension_dir = paths::extensions().unwrap().join("malformed");
            std::fs::create_dir_all(&extension_dir).unwrap();
            std::fs::write(extension_dir.join("malformed.json"), "{not json").unwrap();

            let discovered = discover_extensions();
            let DiscoveredExtension::Invalid(failure) = &discovered[0] else {
                panic!("malformed manifest must be reported");
            };
            assert_eq!(failure.id, "malformed");
            assert_eq!(failure.category, "manifest_json_malformed");
            assert_eq!(
                failure.diagnostic,
                "The extension manifest contains malformed JSON."
            );
            assert!(!failure.diagnostic.contains("not json"));
        });
    }

    #[test]
    fn discovery_skips_shared_asset_roots_declared_by_a_copied_extension() {
        crate::test_support::with_isolated_home(|_| {
            let extensions_dir = paths::extensions().unwrap();
            let extension_dir = extensions_dir.join("fixture");
            std::fs::create_dir_all(&extension_dir).unwrap();
            std::fs::write(
                extension_dir.join("fixture.json"),
                r#"{"name":"Fixture","version":"1.0.0"}"#,
            )
            .unwrap();
            std::fs::write(
                extension_dir.join(".homeboy-extension-root.json"),
                r#"{"shared_assets":["shared-assets",{"path":"dependency-adapters"},"scripts/lib"]}"#,
            )
            .unwrap();
            for root in ["shared-assets", "dependency-adapters", "scripts"] {
                std::fs::create_dir_all(extensions_dir.join(root)).unwrap();
            }

            let discovered = discover_extensions();
            assert_eq!(discovered.len(), 1);
            let DiscoveredExtension::Valid(extension) = &discovered[0] else {
                panic!("fixture extension must be discovered");
            };
            assert_eq!(extension.id, "fixture");
        });
    }

    #[cfg(unix)]
    #[test]
    fn discovery_skips_shared_asset_roots_declared_by_a_linked_extension() {
        crate::test_support::with_isolated_home(|home| {
            let source_root = home.path().join("source");
            let source = source_root.join("fixture");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(
                source.join("fixture.json"),
                r#"{"name":"Fixture","version":"1.0.0"}"#,
            )
            .unwrap();
            std::fs::write(
                source_root.join("homeboy-extension-root.json"),
                r#"{"shared_assets":["scripts/lib"]}"#,
            )
            .unwrap();
            let extensions_dir = paths::extensions().unwrap();
            std::fs::create_dir_all(&extensions_dir).unwrap();
            std::os::unix::fs::symlink(&source, extensions_dir.join("fixture")).unwrap();
            std::fs::create_dir_all(extensions_dir.join("scripts")).unwrap();

            assert_eq!(discover_extensions().len(), 1);
        });
    }

    #[test]
    fn an_undeclared_unknown_field_names_the_installed_homeboy() {
        crate::test_support::with_isolated_home(|_| {
            let extension_dir = paths::extensions().unwrap().join("deserialize");
            std::fs::create_dir_all(&extension_dir).unwrap();
            std::fs::write(
                extension_dir.join("deserialize.json"),
                r#"{"name":"Fixture","version":"1.0.0","notification_transports":[{"future_field":true}]}"#,
            )
            .unwrap();

            let discovered = discover_extensions();
            let DiscoveredExtension::Invalid(failure) = &discovered[0] else {
                panic!("deserialize-incompatible manifest must be reported");
            };
            assert_eq!(failure.category, "manifest_deserialize_incompatible");
            assert_eq!(
                failure.diagnostic,
                "The extension manifest does not match the supported schema."
            );
            let error = load_extension("deserialize").unwrap_err();
            assert!(error.message.contains(&installed_homeboy_version()));
            assert!(error.message.contains("unknown field `future_field`"));
            assert!(error.message.contains("may need a newer Homeboy"));
        });
    }

    #[test]
    fn a_too_old_homeboy_is_named_before_an_unknown_field() {
        crate::test_support::with_isolated_home(|home| {
            let source = home.path().join("source");
            let installed = paths::extensions().unwrap().join("future");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(
                source.join("future.json"),
                r#"{"name":"Fixture","version":"1.0.0","requires":{"homeboy":">=999.0.0"},"notification_transports":[{"future_field":true}]}"#,
            )
            .unwrap();
            let install_error =
                super::super::lifecycle::install(source.to_str().unwrap(), Some("future"))
                    .unwrap_err();
            assert!(!installed.exists());
            std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
            std::fs::rename(source, installed).unwrap();
            let errors = [load_extension("future").unwrap_err(), install_error];
            for error in errors {
                assert_eq!(error.details["problem"], "homeboy_core.incompatible");
                assert_eq!(error.details["diagnostic"]["requires_homeboy"], ">=999.0.0");
                assert!(error.message.contains(&installed_homeboy_version()));
                assert!(!error.message.contains("future_field"));
            }
            let discovered = discover_extensions();
            assert!(
                matches!(&discovered[..], [DiscoveredExtension::Invalid(failure)]
                if failure.category == "controller_version_incompatible")
            );
        });
    }

    #[test]
    fn discovery_reports_validation_incompatible_notification_transport_schema() {
        crate::test_support::with_isolated_home(|_| {
            let extension_dir = paths::extensions().unwrap().join("validation");
            std::fs::create_dir_all(&extension_dir).unwrap();
            std::fs::write(
                extension_dir.join("validation.json"),
                r#"{"name":"Fixture","version":"1.0.0","notification_transports":[{"schema":"homeboy/notification-transport/v2","id":"notify","command":["secret-command"]}]}"#,
            )
            .unwrap();

            let discovered = discover_extensions();
            let DiscoveredExtension::Invalid(failure) = &discovered[0] else {
                panic!("validation-incompatible manifest must be reported");
            };
            assert_eq!(failure.category, "manifest_validation_incompatible");
            assert_eq!(
                failure.diagnostic,
                "The extension manifest contains unsupported configuration."
            );
            assert!(!failure.diagnostic.contains("secret-command"));

            let error = load_extension("validation").expect_err("invalid manifest must not load");
            assert_eq!(error.code, ErrorCode::ConfigInvalidValue);
            assert_eq!(
                error.details["category"],
                "manifest_validation_incompatible"
            );
            assert_eq!(error.details["diagnostic"], failure.diagnostic);
            assert!(error.details.to_string().contains("validation.json"));
            assert!(!error.details.to_string().contains("secret-command"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn broken_extension_link_is_detected_and_reported_with_repair_actions() {
        crate::test_support::with_isolated_home(|_| {
            let extensions_dir = paths::extensions().unwrap();
            std::fs::create_dir_all(&extensions_dir).unwrap();
            let link = extensions_dir.join("sample-runtime");
            let target = extensions_dir.join("missing-sample-runtime");
            std::os::unix::fs::symlink(&target, &link).unwrap();

            let broken = broken_extension_link_in_root(
                &paths::homeboy().expect("config root"),
                "sample-runtime",
            )
            .expect("broken link");
            assert_eq!(broken.id, "sample-runtime");
            assert_eq!(broken.path, link);
            assert_eq!(broken.target, target);
            assert!(is_extension_linked("sample-runtime"));

            let err = load_extension("sample-runtime").expect_err("broken link error");
            assert_eq!(err.code, ErrorCode::ExtensionNotFound);
            assert_eq!(err.details["error"], "target_missing");
            assert!(err.message.contains("target is missing"));
            assert!(err.hints.iter().any(|hint| hint
                .message
                .contains("homeboy extension relink sample-runtime")));
            assert!(err.hints.iter().any(|hint| hint
                .message
                .contains("homeboy extension uninstall sample-runtime")));
            let actions: Vec<ExecutableAction> =
                serde_json::from_value(err.details[homeboy_error::ACTIONS_DETAILS_KEY].clone())
                    .expect("typed repair actions");
            assert_eq!(
                actions
                    .iter()
                    .map(|action| action.id.as_str())
                    .collect::<Vec<_>>(),
                vec![EXTENSION_RELINK_ACTION_ID, EXTENSION_UNINSTALL_ACTION_ID]
            );
            assert_eq!(
                actions[0].args,
                ["extension", "relink", "sample-runtime", "<path>"]
            );
            assert_eq!(
                actions[1].args,
                ["extension", "uninstall", "sample-runtime"]
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn discovery_reports_undeclared_broken_extension_links() {
        crate::test_support::with_isolated_home(|_| {
            let extensions_dir = paths::extensions().unwrap();
            std::fs::create_dir_all(&extensions_dir).unwrap();
            std::os::unix::fs::symlink(
                extensions_dir.join("missing-extension"),
                extensions_dir.join("broken-extension"),
            )
            .unwrap();

            let discovered = discover_extensions();
            let DiscoveredExtension::Invalid(failure) = &discovered[0] else {
                panic!("broken extension link must be reported");
            };
            assert_eq!(failure.id, "broken-extension");
            assert_eq!(failure.category, "target_missing");
        });
    }
}

impl crate::config::ConfigEntity for ExtensionManifest {
    const ENTITY_TYPE: &'static str = "extension";
    const DIR_NAME: &'static str = "extensions";

    fn id(&self) -> &str {
        &self.id
    }
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
    fn not_found_error(id: String, suggestions: Vec<String>) -> crate::Error {
        crate::Error::extension_not_found(id, suggestions)
    }

    /// Extensions are directory-backed: `{config_root}/extensions/{id}/{id}.json`.
    fn config_path_in_root(config_root: &std::path::Path, id: &str) -> std::path::PathBuf {
        crate::paths::extension_manifest_in_root(config_root, id)
    }
}
