use crate::component::{resolve_effective, Component};
use crate::error::{Error, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[cfg(test)]
thread_local! {
    static DISCOVERY_PATHS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    static REMOTE_READ_PATHS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Directories whose Git remote discovery read since the last call.
#[cfg(test)]
pub(crate) fn take_remote_read_paths_for_test() -> Vec<PathBuf> {
    REMOTE_READ_PATHS.with(|paths| std::mem::take(&mut *paths.borrow_mut()))
}

#[cfg(test)]
pub(crate) fn take_discovery_paths_for_test() -> Vec<PathBuf> {
    DISCOVERY_PATHS.with(|paths| std::mem::take(&mut *paths.borrow_mut()))
}

/// Extension ids declared by the committed `homeboy.json` in `dir`, sorted.
///
/// A fresh checkout of the repository (for example a Lab gate workspace) sees
/// only these; extensions linked through a git-excluded or untracked portable
/// config, or through the controller registry alone, are absent there.
pub fn tracked_portable_extension_ids(dir: &Path) -> Vec<String> {
    if !crate::git::is_tracked_path(dir, "homeboy.json") {
        return Vec::new();
    }
    let mut ids: Vec<String> = read_portable_config(dir)
        .ok()
        .flatten()
        .and_then(|config| {
            config
                .get("extensions")
                .and_then(Value::as_object)
                .map(|extensions| extensions.keys().cloned().collect())
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

/// Resolve the repository-owned gate fields at a commit, keeping the host's
/// registration identity and paths. Omitted fields use manifest defaults,
/// not values from a different revision of the registration.
pub fn component_at_commit(
    registered: &Component,
    repository: &Path,
    relative_dir: &Path,
    commit: &str,
) -> Option<Component> {
    let path = relative_dir.join("homeboy.json");
    let object = format!("{commit}:{}", path.to_str()?);
    let bytes = crate::git::run_git_bytes_with_env(
        repository,
        &["cat-file", "blob", &object],
        "read committed component manifest",
        &[("GIT_NO_LAZY_FETCH".into(), "1".into())],
    )
    .ok()?;
    let portable: Value = serde_json::from_slice(&bytes).ok()?;
    let manifest = parse_portable_component(portable, Path::new(&registered.local_path)).ok()?;
    let portable = manifest.component;
    if portable.id != registered.id {
        return None;
    }
    let mut component = registered.clone();
    component.default_verify_gates = portable.default_verify_gates;
    component.default_verify_gates_cover = portable.default_verify_gates_cover;
    component.extensions = portable.extensions;
    component.capability_extensions = portable.capability_extensions;
    component.scripts = portable.scripts;
    component.agent_task.gate_timeout_seconds = portable.agent_task.gate_timeout_seconds;
    Some(component)
}

/// Read a `homeboy.json` portable config from a repo directory.
pub(crate) fn read_portable_config(repo_path: &Path) -> Result<Option<Value>> {
    let config_path = repo_path.join("homeboy.json");
    crate::config::read_optional_json_file_with(
        &config_path,
        |e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("read {}", config_path.display())),
            )
        },
        |e, content| {
            Error::validation_invalid_json(
                e,
                Some("parse homeboy.json".to_string()),
                Some(content.chars().take(200).collect::<String>()),
            )
        },
    )
}

fn explicit_id_hints() -> Vec<String> {
    vec![
        "Add an explicit non-empty id to homeboy.json".to_string(),
        "Example: \"id\": \"my-component\"".to_string(),
    ]
}

fn portable_component_id_from_value(portable: &Value, dir: &Path) -> Result<String> {
    let id_value = portable.get("id").ok_or_else(|| {
        Error::validation_invalid_argument(
            "id",
            format!(
                "homeboy.json at {} is missing required 'id' field",
                dir.display()
            ),
            None,
            Some(explicit_id_hints()),
        )
    })?;

    let Some(id_str) = id_value.as_str() else {
        return Err(Error::validation_invalid_argument(
            "id",
            format!(
                "homeboy.json at {} must define 'id' as a non-empty string",
                dir.display()
            ),
            Some(id_value.to_string()),
            Some(vec![
                "Set id to a string such as \"my-component\"".to_string()
            ]),
        ));
    };

    if id_str.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "id",
            format!("homeboy.json at {} has a blank 'id' field", dir.display()),
            None,
            Some(explicit_id_hints()),
        ));
    }

    crate::engine::identifier::slugify_id(id_str, "component_id")
}

pub fn infer_portable_component_id(dir: &Path) -> Result<String> {
    let portable = read_portable_config(dir)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "local_path",
            format!("No homeboy.json found at {}", dir.display()),
            None,
            None,
        )
    })?;

    portable_component_id_from_value(&portable, dir)
}

pub fn portable_json(component: &Component) -> Result<Value> {
    // Reject blank ids before serialization (#801)
    if component.id.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "id",
            "Cannot write portable config with a blank component ID",
            None,
            Some(vec![
                "Set a valid ID: homeboy component create --local-path <path>".to_string(),
            ]),
        ));
    }

    let mut value = serde_json::to_value(component).map_err(|error| {
        Error::validation_invalid_argument(
            "component",
            "Failed to serialize component to portable config",
            Some(error.to_string()),
            None,
        )
    })?;

    let obj = value.as_object_mut().ok_or_else(|| {
        Error::validation_invalid_argument(
            "component",
            "Portable component config must serialize to an object",
            None,
            None,
        )
    })?;

    obj.insert("id".to_string(), Value::String(component.id.clone()));
    obj.remove("aliases");
    obj.remove("local_path");

    Ok(value)
}

/// Write component data to the repo-local homeboy.json.
///
/// Component-owned fields round-trip through `Component`. Subsystem-owned
/// portable state is preserved only for the explicit keys below; arbitrary
/// unknown fields are dropped so stale metadata cannot masquerade as active
/// component config.
pub fn write_portable_config(dir: &Path, component: &Component) -> Result<()> {
    let path = dir.join("homeboy.json");
    let portable = portable_json(component)?;

    let merged = if path.is_file() {
        if let Ok(Some(existing)) = read_portable_config(dir) {
            merge_portable_config(existing, portable)
        } else {
            portable
        }
    } else {
        portable
    };

    validate_component_remote_urls(&merged)?;

    let content = crate::config::to_string_pretty(&merged)?;
    crate::engine::local_files::write_file_atomic(
        &path,
        &content,
        &format!("write {}", path.display()),
    )
}

pub(crate) fn validate_component_remote_urls(component: &Value) -> Result<()> {
    validate_github_remote_url_field(component, "remote_url")
}

fn validate_github_remote_url_field(component: &Value, field: &str) -> Result<()> {
    let Some(value) = component.get(field) else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }

    let Some(url) = value.as_str() else {
        return Err(Error::validation_invalid_argument(
            field,
            format!("Component {} must be a GitHub remote URL string", field),
            Some(value.to_string()),
            None,
        ));
    };
    if url.trim().is_empty() {
        return Ok(());
    }
    if crate::git::release_download::parse_github_url(url).is_some() {
        return Ok(());
    }

    Err(Error::validation_invalid_argument(
        field,
        format!("Component {} must be a GitHub remote URL", field),
        Some(url.to_string()),
        Some(vec![
            "Use https://github.com/<owner>/<repo>.git".to_string(),
            "Or use git@github.com:<owner>/<repo>.git".to_string(),
            "GitHub Enterprise hosts such as github.example.com are also supported".to_string(),
        ]),
    ))
}

const PORTABLE_SUBSYSTEM_KEYS: &[&str] = &["baselines"];

/// Merge component fields with the explicit non-component portable owners.
fn merge_portable_config(existing: Value, component: Value) -> Value {
    let (existing, mut component) = match (existing, component) {
        (Value::Object(existing), Value::Object(component)) => (existing, component),
        (_, component) => return component,
    };

    for key in PORTABLE_SUBSYSTEM_KEYS {
        if component.contains_key(*key) {
            continue;
        }
        if let Some(value) = existing.get(*key).filter(|value| !value.is_null()) {
            component.insert((*key).to_string(), value.clone());
        }
    }

    if component
        .get("remote_path")
        .and_then(|value| value.as_str())
        .is_some_and(str::is_empty)
    {
        if let Some(value) = existing.get("remote_path").filter(|value| !value.is_null()) {
            component.insert("remote_path".to_string(), value.clone());
        }
    }

    Value::Object(component)
}

pub(crate) fn has_portable_config(path: &Path) -> bool {
    read_portable_config(path).ok().flatten().is_some()
}

pub fn mutate_portable<F>(id: &str, mutator: F) -> Result<Component>
where
    F: FnOnce(&mut Component) -> Result<()>,
{
    let mut component = resolve_effective(Some(id), None, None)?;
    let local_path = PathBuf::from(&component.local_path);

    if !has_portable_config(&local_path) {
        return Err(Error::validation_invalid_argument(
            "component",
            format!(
                "Component '{}' does not have repo-owned homeboy.json. Initialize the repo first with `homeboy component create --local-path {}`",
                id,
                component.local_path
            ),
            Some(id.to_string()),
            None,
        ));
    }

    mutator(&mut component)?;

    write_portable_config(&local_path, &component)?;
    Ok(component)
}

/// Create a virtual (unregistered) Component from a directory's `homeboy.json`.
///
/// If the directory is a git repo and `remote_url` isn't set in the portable config,
/// auto-detects it from `git remote get-url origin`.
pub fn discover_from_portable(dir: &Path) -> Option<Component> {
    match try_discover_from_portable(dir) {
        Ok(component) => component,
        Err(error) => {
            crate::log_status!("warning", "{}", error);
            None
        }
    }
}

pub fn try_discover_from_portable(dir: &Path) -> Result<Option<Component>> {
    Ok(read_portable_component(dir)?.map(|found| found.with_detected_remote(dir)))
}

/// [`try_discover_from_portable`] for a caller that wants one component. A
/// manifest with another id is validated but never asks Git for its remote.
pub(crate) fn try_discover_portable_id(dir: &Path, id: &str) -> Result<Option<Component>> {
    Ok(read_portable_component(dir)?
        .filter(|found| found.component.id == id)
        .map(|found| found.with_detected_remote(dir)))
}

/// Whether `dir` has a valid portable manifest, without asking Git anything.
pub(crate) fn has_portable_component(dir: &Path) -> Result<bool> {
    Ok(read_portable_component(dir)?.is_some())
}

/// A component as its manifest alone describes it.
struct PortableComponent {
    component: Component,
    declares_remote: bool,
}

impl PortableComponent {
    fn with_detected_remote(self, dir: &Path) -> Component {
        let mut component = self.component;
        if !self.declares_remote {
            #[cfg(test)]
            REMOTE_READ_PATHS.with(|paths| paths.borrow_mut().push(dir.to_path_buf()));
            match crate::git::release_download::detect_remote_url_within(
                dir,
                crate::git::DEFAULT_GIT_READ_PROBE_TIMEOUT,
            ) {
                crate::git::BoundedGitRead::Resolved(url) => component.remote_url = Some(url),
                crate::git::BoundedGitRead::TimedOut => {
                    crate::log_status!(
                        "warning",
                        "repository-identity metadata enrichment timed out for {}",
                        dir.display()
                    );
                }
                crate::git::BoundedGitRead::Unresolved => {}
            }
        }
        component
    }
}

fn read_portable_component(dir: &Path) -> Result<Option<PortableComponent>> {
    #[cfg(test)]
    DISCOVERY_PATHS.with(|paths| paths.borrow_mut().push(dir.to_path_buf()));
    let Some(portable) = read_portable_config(dir)? else {
        return Ok(None);
    };

    parse_portable_component(portable, dir).map(Some)
}

fn parse_portable_component(portable: Value, dir: &Path) -> Result<PortableComponent> {
    let id = portable_component_id_from_value(&portable, dir)?;
    let local_path = dir.to_string_lossy().to_string();

    let mut json = portable;
    if let Some(obj) = json.as_object_mut() {
        obj.insert("id".to_string(), Value::String(id));
        obj.insert("local_path".to_string(), Value::String(local_path));
        obj.entry("remote_path".to_string())
            .or_insert(Value::String(String::new()));
    }
    let declares_remote = json.get("remote_url").is_some();

    serde_json::from_value::<Component>(json)
        .map(|component| PortableComponent {
            component,
            declares_remote,
        })
        .map_err(|error| {
            Error::validation_invalid_json(
                error,
                Some(format!(
                    "parse component config at {}",
                    dir.join("homeboy.json").display()
                )),
                None,
            )
        })
}

/// Parse a component from a raw `homeboy.json` payload that is not backed by a
/// local checkout on this host — for example, fetched directly from a GitHub
/// repository at a release tag when no `local_path` is available (#14782).
///
/// This is [`try_discover_from_portable`]'s JSON-to-`Component` conversion
/// without the directory-specific steps that assume a checkout exists:
/// `local_path` is left at its default (empty) and `remote_url` is not
/// auto-detected via `git remote get-url`, since there is no working tree to
/// read it from. Callers that have an alternate `remote_url` source (e.g. the
/// standalone component registry) apply it through the existing standalone
/// fallback layer, same as any other portable config missing that field.
///
/// `context` is used only to describe the source in error messages — it need
/// not be a real filesystem path.
pub(crate) fn component_from_portable_bytes(bytes: &[u8], context: &Path) -> Result<Component> {
    let mut json: Value = serde_json::from_slice(bytes).map_err(|error| {
        Error::validation_invalid_json(
            error,
            Some(format!("parse homeboy.json from {}", context.display())),
            Some(String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).to_string()),
        )
    })?;

    let id = portable_component_id_from_value(&json, context)?;
    if let Some(obj) = json.as_object_mut() {
        obj.insert("id".to_string(), Value::String(id));
        obj.entry("remote_path".to_string())
            .or_insert(Value::String(String::new()));
    }

    serde_json::from_value::<Component>(json).map_err(|error| {
        Error::validation_invalid_json(
            error,
            Some(format!("parse component config from {}", context.display())),
            None,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Writing back a component keeps the portable subsystem keys other tools
    /// own, drops unknown keys, and never blanks a real `remote_path` with the
    /// empty default `discover_from_portable` produces.
    #[test]
    fn write_preserves_portable_subsystem_fields_and_drops_unknown_fields() {
        let dir = TempDir::new().expect("temp dir");

        let initial = serde_json::json!({
            "id": "test-comp",
            "remote_path": "wp-content/plugins/test",
            "baselines": { "lint": { "item_count": 42 } },
            "custom_field": "preserve-me"
        });
        fs::write(
            dir.path().join("homeboy.json"),
            serde_json::to_string_pretty(&initial).unwrap(),
        )
        .unwrap();

        let component = Component::new(
            "test-comp".to_string(),
            dir.path().to_string_lossy().to_string(),
            String::new(),
            None,
        );
        write_portable_config(dir.path(), &component).expect("write should succeed");

        let content = fs::read_to_string(dir.path().join("homeboy.json")).unwrap();
        let result: Value = serde_json::from_str(&content).unwrap();

        assert_eq!(
            result["baselines"]["lint"]["item_count"].as_i64(),
            Some(42),
            "baselines should be preserved"
        );
        assert!(
            result.get("custom_field").is_none(),
            "unknown fields should not be preserved as active config"
        );
        assert_eq!(result["id"].as_str(), Some("test-comp"));
        assert_eq!(
            result["remote_path"].as_str(),
            Some("wp-content/plugins/test"),
            "remote_path should not be blanked by an empty component value"
        );
    }

    #[test]
    fn component_runtimes_survive_portable_load_and_save() {
        let dir = TempDir::new().expect("temp dir");
        let declared = serde_json::json!({
            "id": "runtime-fixture",
            "runtimes": { "node": { "version": "24" } }
        });
        fs::write(
            dir.path().join("homeboy.json"),
            serde_json::to_string(&declared).unwrap(),
        )
        .unwrap();

        let component = discover_from_portable(dir.path()).expect("discover component");
        assert_eq!(component.runtimes["node"].version, "24");
        write_portable_config(dir.path(), &component).expect("save component");
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join("homeboy.json")).unwrap())
                .unwrap();
        assert_eq!(saved["runtimes"], declared["runtimes"]);
        let reloaded = discover_from_portable(dir.path()).expect("reload component");
        assert_eq!(reloaded.runtimes, component.runtimes);
    }

    #[test]
    fn blank_id_rejected_by_portable_json() {
        let component = Component::new(
            String::new(), // blank id
            "/tmp".to_string(),
            "/remote".to_string(),
            None,
        );
        let result = portable_json(&component);
        assert!(result.is_err(), "blank id should be rejected");
    }

    #[test]
    fn merge_config_roundtrip_preserves_component_id_regression() {
        // Regression test for #1140: component identity must be part of the typed
        // serialization round-trip so portable mutations do not need to restore it.
        let mut component = Component::new(
            "intelligence".to_string(),
            "/tmp/intelligence".to_string(),
            "wp-content/plugins/intelligence".to_string(),
            None,
        );

        let patch = serde_json::json!({ "local_path": "/new/path" });
        crate::config::merge_config(&mut component, patch, &[]).expect("merge should succeed");

        assert_eq!(component.id, "intelligence");
        assert_eq!(component.local_path, "/new/path");
    }

    /// A `homeboy.json` without a usable id is not a component: discovery skips
    /// it, and explicit id inference fails with an actionable validation error.
    #[test]
    fn missing_or_blank_id_in_homeboy_json_is_not_a_component() {
        for (json, expected) in [
            (
                serde_json::json!({ "remote_path": "wp-content/plugins/test" }),
                "missing required 'id' field",
            ),
            (
                serde_json::json!({ "id": "", "remote_path": "wp-content/plugins/test" }),
                "blank 'id' field",
            ),
            (
                serde_json::json!({ "id": "   ", "remote_path": "wp-content/plugins/test" }),
                "blank 'id' field",
            ),
        ] {
            let dir = TempDir::new().expect("temp dir");
            fs::write(
                dir.path().join("homeboy.json"),
                serde_json::to_string_pretty(&json).unwrap(),
            )
            .unwrap();

            assert!(discover_from_portable(dir.path()).is_none(), "{json}");
            let error = infer_portable_component_id(dir.path()).expect_err("id must fail");
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            let rendered = error.to_string();
            assert!(rendered.contains(expected), "{rendered}");
            assert!(
                error
                    .details
                    .to_string()
                    .contains("Add an explicit non-empty id to homeboy.json"),
                "{}",
                error.details
            );
        }
    }

    #[test]
    fn write_rejects_invalid_remote_url() {
        let dir = TempDir::new().expect("temp dir");
        let mut component = Component::new(
            "test-comp".to_string(),
            dir.path().to_string_lossy().to_string(),
            String::new(),
            None,
        );
        component.remote_url = Some("/Users/user/Developer/homeboy".to_string());

        let result = write_portable_config(dir.path(), &component);

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().code.as_str(),
            "validation.invalid_argument"
        );
        assert!(!dir.path().join("homeboy.json").exists());
    }

    #[test]
    fn test_validate_component_remote_urls_rejects_invalid_merge_without_rewriting_homeboy_json() {
        crate::test_support::with_isolated_home(|home| {
            let repo = home.path().join("my-comp");
            fs::create_dir_all(&repo).unwrap();
            let original = serde_json::json!({
                "id": "my-comp",
                "remote_url": "https://github.com/Extra-Chill/homeboy.git"
            });
            fs::write(
                repo.join("homeboy.json"),
                serde_json::to_string_pretty(&original).unwrap(),
            )
            .unwrap();

            let standalone_dir = home.path().join(".config/homeboy/components");
            fs::create_dir_all(&standalone_dir).unwrap();
            fs::write(
                standalone_dir.join("my-comp.json"),
                serde_json::json!({ "local_path": repo.to_string_lossy() }).to_string(),
            )
            .unwrap();

            let patch = r#"{"remote_url":"/Users/user/Developer/homeboy"}"#;
            let result = crate::component::mutations::merge(Some("my-comp"), patch, &[]);

            assert!(result.is_err());
            assert_eq!(
                result.unwrap_err().code.as_str(),
                "validation.invalid_argument"
            );

            let content = fs::read_to_string(repo.join("homeboy.json")).unwrap();
            let json: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert_eq!(
                json.get("remote_url").and_then(|v| v.as_str()),
                Some("https://github.com/Extra-Chill/homeboy.git")
            );
        });
    }

    #[test]
    fn write_accepts_github_and_github_enterprise_remote_urls() {
        for remote_url in [
            "https://github.com/Extra-Chill/homeboy.git",
            "git@github.example.com:example-org/intelligence.git",
        ] {
            let dir = TempDir::new().expect("temp dir");
            let mut component = Component::new(
                "test-comp".to_string(),
                dir.path().to_string_lossy().to_string(),
                String::new(),
                None,
            );
            component.remote_url = Some(remote_url.to_string());

            write_portable_config(dir.path(), &component).expect("GitHub remotes should be valid");

            let content = fs::read_to_string(dir.path().join("homeboy.json")).unwrap();
            let json: Value = serde_json::from_str(&content).unwrap();
            assert_eq!(json["remote_url"].as_str(), Some(remote_url));
        }
    }

    #[test]
    fn component_from_portable_bytes_parses_a_checkout_less_payload() {
        let bytes = serde_json::json!({
            "id": "data-machine",
            "remote_path": "wp-content/plugins/data-machine",
            "build_artifact": "dist/data-machine.zip"
        })
        .to_string();

        let component =
            component_from_portable_bytes(bytes.as_bytes(), Path::new("owner/repo @ v1.2.3"))
                .expect("checkout-less payload parses");

        assert_eq!(component.id, "data-machine");
        assert_eq!(component.remote_path, "wp-content/plugins/data-machine");
        assert_eq!(
            component.build_artifact.as_deref(),
            Some("dist/data-machine.zip")
        );
        // No checkout exists to read `local_path` from, and no git tree exists
        // to auto-detect `remote_url` from — both stay unset here so the caller's
        // standalone-registry fallback (or attachment normalization) supplies them.
        assert_eq!(component.local_path, "");
        assert!(component.remote_url.is_none());

        let bare = serde_json::json!({ "id": "data-machine" }).to_string();
        let component =
            component_from_portable_bytes(bare.as_bytes(), Path::new("owner/repo @ v1.2.3"))
                .expect("payload without remote_path parses");
        assert_eq!(component.remote_path, "");
    }

    #[test]
    fn component_from_portable_bytes_requires_a_non_blank_id() {
        let bytes = serde_json::json!({ "remote_path": "wp-content/plugins/x" }).to_string();

        let error = component_from_portable_bytes(bytes.as_bytes(), Path::new("owner/repo @ v1"))
            .expect_err("missing id must fail");

        assert!(error.message.contains("missing required 'id' field"));
    }

    #[test]
    fn component_from_portable_bytes_rejects_invalid_json() {
        let error = component_from_portable_bytes(b"not json", Path::new("owner/repo @ v1"))
            .expect_err("invalid JSON must fail");

        // `validation_invalid_json` puts the caller-supplied context in
        // `details.context`, not in `message` (see homeboy-error).
        let context = error
            .details
            .get("context")
            .and_then(serde_json::Value::as_str)
            .expect("error carries a context detail");
        assert!(context.contains("parse homeboy.json"));
    }
}
