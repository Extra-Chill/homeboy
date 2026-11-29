use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::MaterializedRig;

pub(super) fn failures(rigs: &[MaterializedRig]) -> Vec<String> {
    rigs.iter().flat_map(rig_failures).collect()
}

fn rig_failures(rig: &MaterializedRig) -> Vec<String> {
    let Some(presets) = rig.value.get("bench_setting_presets") else {
        return Vec::new();
    };
    let rel = &rig.rel;
    let presets: BTreeMap<String, BTreeMap<String, String>> =
        match serde_json::from_value(presets.clone()) {
            Ok(presets) => presets,
            Err(error) => return vec![format!("{rel}: invalid bench_setting_presets: {error}")],
        };
    let bench = &rig.value["bench"];
    let defaults = component_defaults(&rig.value, bench);
    let accepted: BTreeSet<_> = bench["accepted_settings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(
            defaults
                .iter()
                .flat_map(|values| values.keys().map(String::as_str)),
        )
        .collect();

    let mut failures = Vec::new();
    for (name, settings) in presets {
        for key in settings.keys() {
            let root = key.split('.').next().unwrap_or(key);
            if key.split('.').any(str::is_empty)
                || !accepted.contains(root) && !accepted.contains(key.as_str())
            {
                failures.push(format!(
                    "{rel}: bench setting preset '{name}' has unknown key '{key}'; declare it in bench.accepted_settings"
                ));
            }
        }
        let overrides: Vec<_> = settings.into_iter().collect();
        if !overrides.is_empty()
            && !defaults.is_empty()
            && defaults.iter().all(|values| {
                let mut effective = values.clone();
                homeboy_core::extension::invoke::apply_setting_overrides(
                    &mut effective,
                    &overrides,
                    &[],
                );
                effective == *values
            })
        {
            failures.push(format!(
                "{rel}: bench setting preset '{name}' is redundant: all values already match the rig's component defaults"
            ));
        }
    }
    failures
}

fn component_defaults(rig: &Value, bench: &Value) -> Vec<serde_json::Map<String, Value>> {
    let components: Vec<_> = bench["components"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let ids: Vec<_> = if components.is_empty() {
        bench["default_component"].as_str().into_iter().collect()
    } else {
        components
    };
    ids.into_iter()
        .flat_map(|id| {
            let configs = rig["components"][id]["extensions"].as_object();
            let mut settings: Vec<_> = configs
                .into_iter()
                .flat_map(|extensions| extensions.values())
                .map(|config| {
                    serde_json::from_value::<homeboy_core::component::ScopedExtensionConfig>(
                        config.clone(),
                    )
                    .map(|config| config.settings.into_iter().collect())
                    .unwrap_or_default()
                })
                .collect();
            if settings.is_empty() {
                settings.push(serde_json::Map::new());
            }
            settings
        })
        .collect()
}
