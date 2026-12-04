//! Rig component resolution helpers.

use std::collections::HashMap;

use homeboy_core::component::{self, Component, ScopedExtensionConfig};
use homeboy_core::error::{Error, Result};

use super::spec::{ComponentSpec, RigSpec};

/// Resolve a rig workload override only when the component declares extensions.
pub fn resolve_workload_component(spec: &RigSpec, component_id: &str) -> Option<Component> {
    let rig_component = spec.components.get(component_id)?;
    let mut extensions = rig_component.extensions.clone()?;
    expand_rig_extension_settings(spec, &mut extensions);
    let mut component = resolve_component(spec, component_id).ok()?;
    component.remote_url = rig_component.remote_url.clone().or(component.remote_url);
    component.extensions = Some(extensions);
    component::resolve_remote_path(&mut component);
    Some(component)
}

pub fn expand_rig_extension_settings(
    spec: &RigSpec,
    extensions: &mut HashMap<String, ScopedExtensionConfig>,
) {
    for extension in extensions.values_mut() {
        for value in extension.settings.values_mut() {
            expand_rig_setting_value(spec, value);
        }
    }
}

fn expand_rig_setting_value(spec: &RigSpec, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(raw) => {
            *raw = super::expand::expand_vars(spec, raw);
        }
        serde_json::Value::Array(values) => {
            for value in values {
                expand_rig_setting_value(spec, value);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                expand_rig_setting_value(spec, value);
            }
        }
        _ => {}
    }
}

pub fn resolve_component_path(rig: &RigSpec, component_id: &str) -> Result<String> {
    resolve_component(rig, component_id).map(|component| component.local_path)
}

pub fn resolve_component(rig: &RigSpec, component_id: &str) -> Result<Component> {
    let spec = rig.components.get(component_id).ok_or_else(|| {
        Error::validation_invalid_argument(
            "components",
            format!(
                "component '{component_id}' not declared in rig '{}'",
                rig.id
            ),
            Some(component_id.to_string()),
            None,
        )
    })?;

    let registry_id = spec
        .component_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(component_id);

    if let Some(path) = rig.effective_component_paths.get(component_id) {
        return Ok(component_from_spec(component_id, spec, path.clone(), None));
    }

    let mut attempts = Vec::new();

    if let Some(path) = super::expand::component_path_override_from_env(&rig.id, component_id) {
        attempts.push(format!(
            "{} override env",
            super::expand::rig_component_path_override_env_name(&rig.id, component_id)
        ));
        return Ok(component_from_spec(component_id, spec, path, None));
    }

    let explicit_path = expand_component_path(rig, &spec.path);
    if !explicit_path.trim().is_empty() {
        attempts.push("path".to_string());
        return Ok(component_from_spec(component_id, spec, explicit_path, None));
    }
    if !spec.path.trim().is_empty() {
        attempts.push("path expanded to an empty value".to_string());
    }

    attempts.push(format!("component registry id `{registry_id}`"));
    if let Ok(mut registered) = component::resolve_effective(Some(registry_id), None, None) {
        apply_rig_component_overrides(component_id, spec, &mut registered);
        return Ok(registered);
    }

    if let Some(path) = path_from_path_setting(spec) {
        attempts.push(format!(
            "path_setting `{}`",
            spec.path_setting.as_deref().unwrap_or_default()
        ));
        return Ok(component_from_spec(
            component_id,
            spec,
            path,
            Some(registry_id),
        ));
    }
    if let Some(path_setting) = spec.path_setting.as_deref() {
        attempts.push(format!("path_setting `{path_setting}` was unset or empty"));
    }

    Err(Error::validation_invalid_argument(
        "components",
        format!(
            "rig '{}' could not resolve component '{}' to a local path",
            rig.id, component_id
        ),
        Some(component_id.to_string()),
        Some(attempts),
    ))
}

fn component_from_spec(
    component_id: &str,
    spec: &ComponentSpec,
    local_path: String,
    registry_id: Option<&str>,
) -> Component {
    let mut component = Component {
        id: registry_id.unwrap_or(component_id).to_string(),
        local_path,
        remote_url: spec.remote_url.clone(),
        extensions: spec.extensions.clone(),
        ..Component::default()
    };
    component::resolve_remote_path(&mut component);
    component
}

fn apply_rig_component_overrides(
    component_id: &str,
    spec: &ComponentSpec,
    component: &mut Component,
) {
    if component.id.is_empty() {
        component.id = component_id.to_string();
    }
    if let Some(remote_url) = spec.remote_url.clone() {
        component.remote_url = Some(remote_url);
    }
    if let Some(extensions) = spec.extensions.clone() {
        component.extensions = Some(extensions);
    }
    component::resolve_remote_path(component);
}

fn path_from_path_setting(spec: &ComponentSpec) -> Option<String> {
    let setting = spec.path_setting.as_deref()?.trim();
    if setting.is_empty() {
        return None;
    }
    let value = std::env::var(setting).ok()?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(homeboy_core::expand::expand_with_tilde(value, |_| None))
}

fn expand_component_path(rig: &RigSpec, path: &str) -> String {
    if path.trim().is_empty() {
        return String::new();
    }
    homeboy_core::expand::expand_with_tilde(path, |token| {
        if token == "package.root" {
            if let Some(package_root) = super::local_package_root(&rig.id) {
                return Some(package_root.to_string_lossy().to_string());
            }
            return super::install::read_source_metadata(&rig.id)
                .map(|metadata| metadata.package_path);
        }
        token
            .strip_prefix("env.")
            .map(|name| std::env::var(name).unwrap_or_default())
    })
}

pub fn component_ref(spec: &ComponentSpec) -> Option<String> {
    spec.r#ref.clone().or_else(|| spec.default_ref.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::test_support::with_isolated_home;
    use std::collections::HashMap;

    fn rig_with_component(component: ComponentSpec) -> RigSpec {
        RigSpec {
            id: "sample-rig".to_string(),
            components: HashMap::from([("app".to_string(), component)]),
            ..RigSpec::default()
        }
    }

    fn component_spec() -> ComponentSpec {
        ComponentSpec {
            path: String::new(),
            component_id: None,
            path_setting: None,
            checkout_root: None,
            remote_url: None,
            lab_stack: None,
            branch: None,
            r#ref: None,
            default_ref: None,
            extensions: None,
        }
    }

    #[test]
    fn resolves_component_path_from_registry_id() {
        with_isolated_home(|home| {
            let checkout = tempfile::tempdir().expect("checkout");
            let components = home.path().join(".config/homeboy/components");
            std::fs::create_dir_all(&components).expect("components dir");
            std::fs::write(
                components.join("registry-app.json"),
                serde_json::json!({ "local_path": checkout.path() }).to_string(),
            )
            .expect("component registration");

            let mut spec = component_spec();
            spec.component_id = Some("registry-app".to_string());
            let rig = rig_with_component(spec);

            let path = resolve_component_path(&rig, "app").expect("component path");
            assert_eq!(path, checkout.path().to_string_lossy());
        });
    }

    #[test]
    fn unresolved_component_reports_attempted_sources() {
        with_isolated_home(|_home| {
            let old_setting = std::env::var("HOMEBOY_TEST_APP_PATH").ok();
            std::env::remove_var("HOMEBOY_TEST_APP_PATH");

            let mut spec = component_spec();
            spec.component_id = Some("missing-app".to_string());
            spec.path_setting = Some("HOMEBOY_TEST_APP_PATH".to_string());
            let rig = rig_with_component(spec);

            let error = resolve_component_path(&rig, "app").unwrap_err();
            let rendered = format!("{error:?}");
            assert!(rendered.contains("missing-app"));
            assert!(rendered.contains("HOMEBOY_TEST_APP_PATH"));

            match old_setting {
                Some(value) => std::env::set_var("HOMEBOY_TEST_APP_PATH", value),
                None => std::env::remove_var("HOMEBOY_TEST_APP_PATH"),
            }
        });
    }

    #[test]
    fn lab_stack_contract_rejects_mutable_or_ambiguous_declarations() {
        let sha = "0123456789abcdef0123456789abcdef01234567".to_string();
        let stack = crate::spec::LabStackSpec {
            repository: "https://example.test/app.git".to_string(),
            base: crate::spec::LabStackRef {
                reference: "refs/heads/main".to_string(),
                sha,
            },
            prs: vec![crate::spec::LabStackPrSpec {
                number: 4,
                head: crate::spec::LabStackRef {
                    reference: "refs/pull/4/head".to_string(),
                    sha: "short".to_string(),
                },
                merge_mainline: Some(0),
            }],
        };

        assert!(stack.validate().unwrap_err().contains("full 40-character"));
    }
}
