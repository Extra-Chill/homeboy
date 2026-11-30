use homeboy_core::error::{Error, Result};
use homeboy_extension_contract::manifest_action_config::SettingConfig;
use std::collections::HashMap;
use std::path::Path;

pub(super) fn serialize_settings(settings: &HashMap<String, serde_json::Value>) -> Result<String> {
    serde_json::to_string(settings).map_err(|e| {
        Error::internal_json(
            e.to_string(),
            Some("serialize extension settings".to_string()),
        )
    })
}

const VALIDATION_DEPENDENCIES_KEY: &str = "validation_dependencies";

/// Merge the checkout's own `validation_dependencies` declaration into the
/// component/project extension settings.
///
/// The checkout being validated owns its validation dependencies: a worktree or
/// PR branch that adds `validation_dependencies` to its `homeboy.json` must be
/// able to prove that change before merge (#17066). The checkout declaration is
/// read with the same manifest reader the hygiene recipe uses
/// (`hygiene::validation_dependency_entries`, which unions the top-level and
/// every per-extension declaration), so the hygiene recipe and the actual run
/// agree. Raw entries are merged: dependency strings and structured objects
/// (for example `{"source_type":"wp.org","slug":"bbpress"}`) are both
/// preserved and deduplicated by JSON value. The result is the union of the
/// registered component config and the checkout declaration — neither silently
/// overrides the other. `--setting`/`--setting-json` overrides are applied
/// later and still win.
pub(super) fn overlay_checkout_validation_dependencies(
    checkout_path: &Path,
    extension_settings: &[(String, serde_json::Value)],
) -> Result<Vec<(String, serde_json::Value)>> {
    let mut settings = extension_settings.to_vec();
    let declared = homeboy_core::hygiene::validation_dependency_entries(checkout_path)?;
    if declared.is_empty() {
        return Ok(settings);
    }

    let registered = match settings
        .iter()
        .rev()
        .find(|(key, _)| key == VALIDATION_DEPENDENCIES_KEY)
        .map(|(_, value)| value)
    {
        Some(value) if !value.is_null() => value
            .as_array()
            .ok_or_else(invalid_validation_dependencies)?
            .clone(),
        _ => Vec::new(),
    };

    let mut merged: Vec<serde_json::Value> = Vec::new();
    for entry in registered.iter().chain(declared.iter()) {
        let entry = normalize_validation_dependency_entry(entry)?;
        if !merged.contains(&entry) {
            merged.push(entry);
        }
    }

    settings.retain(|(key, _)| key != VALIDATION_DEPENDENCIES_KEY);
    settings.push((
        VALIDATION_DEPENDENCIES_KEY.to_string(),
        serde_json::Value::Array(merged),
    ));
    Ok(settings)
}

/// A dependency entry is a nonempty (trimmed) string or a structured object.
fn normalize_validation_dependency_entry(entry: &serde_json::Value) -> Result<serde_json::Value> {
    match entry {
        serde_json::Value::String(id) if !id.trim().is_empty() => {
            Ok(serde_json::Value::String(id.trim().to_string()))
        }
        serde_json::Value::Object(_) => Ok(entry.clone()),
        _ => Err(invalid_validation_dependencies()),
    }
}

fn invalid_validation_dependencies() -> Error {
    Error::validation_invalid_argument(
        VALIDATION_DEPENDENCIES_KEY,
        "expected an array of nonempty dependency strings or dependency objects; use [] for no dependencies",
        None,
        None,
    )
}

pub(crate) fn build_settings_json(
    manifest_settings: &[SettingConfig],
    extension_settings: &[(String, serde_json::Value)],
    settings_overrides: &[(String, String)],
    settings_json_overrides: &[(String, serde_json::Value)],
) -> Result<String> {
    let mut settings = serde_json::json!({});

    if let serde_json::Value::Object(ref mut obj) = settings {
        for setting in manifest_settings {
            if let Some(default) = &setting.default {
                obj.insert(setting.id.clone(), default.clone());
            }
        }
    }

    // Apply component/project extension settings — preserves arrays, objects, etc.
    if let serde_json::Value::Object(ref mut obj) = settings {
        for (key, value) in extension_settings {
            obj.insert(key.clone(), value.clone());
        }

        apply_setting_overrides(obj, settings_overrides, settings_json_overrides);
    }

    homeboy_core::config::to_json_string(&settings)
}

/// Apply invocation settings above existing defaults, merging dotted string
/// keys first and replacing whole values with typed JSON overrides last.
pub fn apply_setting_overrides(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    string_overrides: &[(String, String)],
    json_overrides: &[(String, serde_json::Value)],
) {
    for (key, value) in string_overrides {
        merge_string_setting_override(settings, key, value);
    }
    settings.extend(json_overrides.iter().cloned());
}

fn merge_string_setting_override(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &str,
) {
    let Some((root, child_path)) = key.split_once('.') else {
        settings.insert(
            key.to_string(),
            serde_json::Value::String(value.to_string()),
        );
        return;
    };

    if root.is_empty() || child_path.is_empty() || child_path.split('.').any(str::is_empty) {
        settings.insert(
            key.to_string(),
            serde_json::Value::String(value.to_string()),
        );
        return;
    }

    let root_value = settings
        .entry(root.to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !root_value.is_object() {
        *root_value = serde_json::Value::Object(serde_json::Map::new());
    }

    let mut current = root_value.as_object_mut().expect("root setting is object");
    let mut parts = child_path.split('.').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(
                part.to_string(),
                serde_json::Value::String(value.to_string()),
            );
            return;
        }

        let child = current
            .entry(part.to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !child.is_object() {
            *child = serde_json::Value::Object(serde_json::Map::new());
        }
        current = child.as_object_mut().expect("nested setting is object");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(
        manifest: Option<&str>,
        registered: &[(String, serde_json::Value)],
    ) -> serde_json::Value {
        let checkout = tempfile::tempdir().expect("checkout");
        if let Some(manifest) = manifest {
            std::fs::write(checkout.path().join("homeboy.json"), manifest).expect("manifest");
        }
        let settings =
            overlay_checkout_validation_dependencies(checkout.path(), registered).expect("overlay");
        let json = build_settings_json(&[], &settings, &[], &[]).expect("settings json");
        serde_json::from_str(&json).expect("parse")
    }

    fn registered() -> Vec<(String, serde_json::Value)> {
        vec![
            (
                "validation_dependencies".to_string(),
                serde_json::json!(["primary"]),
            ),
            ("other".to_string(), serde_json::json!("kept")),
        ]
    }

    #[test]
    fn checkout_top_level_validation_dependencies_merge_with_registered_config() {
        let parsed = overlay(
            Some(
                r#"{"id":"studio","validation_dependencies":["data-machine","extrachill-analytics","primary"]}"#,
            ),
            &registered(),
        );
        assert_eq!(
            parsed["validation_dependencies"],
            serde_json::json!(["primary", "data-machine", "extrachill-analytics"])
        );
        assert_eq!(parsed["other"], serde_json::json!("kept"));
    }

    #[test]
    fn checkout_declarations_match_hygiene_parser() {
        let manifest = r#"{"validation_dependencies":["top"],"extensions":{"wordpress":{"settings":{"validation_dependencies":["scoped"]}},"other":{"validation_dependencies":["sibling"]}}}"#;
        let parsed = overlay(Some(manifest), &[]);
        let mut merged: Vec<String> = parsed["validation_dependencies"]
            .as_array()
            .expect("array")
            .iter()
            .map(|value| value.as_str().expect("string").to_string())
            .collect();
        merged.sort();
        assert_eq!(merged, vec!["scoped", "sibling", "top"]);

        let checkout = tempfile::tempdir().expect("checkout");
        std::fs::write(checkout.path().join("homeboy.json"), manifest).expect("manifest");
        let hygiene_ids =
            homeboy_core::hygiene::validation_dependency_ids(checkout.path()).expect("ids");
        assert_eq!(merged, hygiene_ids);
    }

    #[test]
    fn structured_and_string_entries_merge_once_each() {
        let manifest = r#"{"validation_dependencies":["data-machine",{"source_type":"wp.org","slug":"bbpress"}],"extensions":{"wordpress":{"settings":{"validation_dependencies":[{"source_type":"github","repo":"o/r","slug":"s","package_path":"p"},"primary"]}}}}"#;
        let registered = vec![(
            "validation_dependencies".to_string(),
            serde_json::json!(["primary", {"source_type":"wp.org","slug":"bbpress"}]),
        )];
        let parsed = overlay(Some(manifest), &registered);
        assert_eq!(
            parsed["validation_dependencies"],
            serde_json::json!([
                "primary",
                {"source_type":"wp.org","slug":"bbpress"},
                "data-machine",
                {"source_type":"github","repo":"o/r","slug":"s","package_path":"p"}
            ])
        );
    }

    #[test]
    fn invalid_validation_dependency_entries_are_rejected() {
        let checkout = tempfile::tempdir().expect("checkout");
        std::fs::write(
            checkout.path().join("homeboy.json"),
            r#"{"validation_dependencies":["declared"]}"#,
        )
        .expect("manifest");
        for value in [
            serde_json::json!("declared"),
            serde_json::json!([42]),
            serde_json::json!([" "]),
        ] {
            let registered = vec![("validation_dependencies".to_string(), value)];
            assert!(
                overlay_checkout_validation_dependencies(checkout.path(), &registered).is_err()
            );
        }
    }

    #[test]
    fn registered_settings_apply_when_checkout_declares_nothing() {
        let parsed = overlay(Some(r#"{"id":"studio"}"#), &registered());
        assert_eq!(
            parsed["validation_dependencies"],
            serde_json::json!(["primary"])
        );
        let parsed = overlay(None, &registered());
        assert_eq!(
            parsed["validation_dependencies"],
            serde_json::json!(["primary"])
        );
    }

    #[test]
    fn explicit_setting_json_override_still_wins() {
        let checkout = tempfile::tempdir().expect("checkout");
        std::fs::write(
            checkout.path().join("homeboy.json"),
            r#"{"validation_dependencies":["declared"]}"#,
        )
        .expect("manifest");
        let settings =
            overlay_checkout_validation_dependencies(checkout.path(), &[]).expect("overlay");
        let json = build_settings_json(
            &[],
            &settings,
            &[],
            &[("validation_dependencies".to_string(), serde_json::json!([]))],
        )
        .expect("settings json");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["validation_dependencies"], serde_json::json!([]));
    }
}
