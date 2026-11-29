use homeboy::core::{Error, Result};
use homeboy::rig::{self, RigSourceContext, RigSpec};
use serde::Serialize;
use serde_json::Value;

use super::{bench_config_root, matrix, ordered_rig_ids, BenchRunArgs, SettingArgs};

pub(super) fn effective_settings(args: &BenchRunArgs, spec: &RigSpec) -> Result<SettingArgs> {
    let mut settings = args.setting_args.clone();
    let Some(name) = args.preset.as_ref() else {
        return Ok(settings);
    };
    let preset = spec.bench_setting_presets.get(name).ok_or_else(|| {
        let available: Vec<_> = spec.bench_setting_presets.keys().cloned().collect();
        let choices = if available.is_empty() {
            "<none>".to_string()
        } else {
            available.join(", ")
        };
        Error::validation_invalid_argument(
            "preset",
            format!(
                "unknown bench preset '{name}' for rig '{}'; available presets: {choices}",
                spec.id
            ),
            Some(name.clone()),
            Some(available),
        )
    })?;

    // A whole-object CLI override also replaces any preset fields below it.
    let overrides = |key: &str| {
        settings
            .setting
            .iter()
            .map(|(key, _)| key)
            .chain(settings.setting_json.iter().map(|(key, _)| key))
            .any(|cli| {
                key == cli
                    || key
                        .strip_prefix(cli.as_str())
                        .is_some_and(|suffix| suffix.starts_with('.'))
            })
    };
    let mut expanded: Vec<_> = preset
        .iter()
        .filter(|(key, _)| !overrides(key))
        .map(|(key, value)| (key.clone(), rig::expand::expand_vars(spec, value)))
        .collect();
    expanded.append(&mut settings.setting);
    settings.setting = expanded;
    Ok(settings)
}

pub(super) fn apply_overrides(settings: &mut serde_json::Map<String, Value>, args: &SettingArgs) {
    homeboy::core::extension::invoke::apply_setting_overrides(
        settings,
        &args.setting,
        &args.setting_json,
    );
}

#[derive(Serialize)]
pub struct BenchPlan {
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<String>,
    iterations: u64,
    rigs: Vec<RigSettingsPlan>,
}

#[derive(Serialize)]
struct RigSettingsPlan {
    rig_id: String,
    scenario_ids: Vec<String>,
    settings: serde_json::Map<String, Value>,
}

pub(super) fn plan(args: &BenchRunArgs) -> Result<BenchPlan> {
    let config_root = bench_config_root()?;
    let rigs = ordered_rig_ids(args)
        .into_iter()
        .map(|rig_id| {
            let mut spec = RigSourceContext::load_for_invocation(&config_root, &rig_id)?.spec;
            matrix::apply_bench_path_override(&mut spec, args);
            let scenario_ids = matrix::selected_scenario_ids(args, Some(&spec))?;
            let overrides = effective_settings(args, &spec)?;
            let mut settings = serde_json::Map::new();
            apply_overrides(&mut settings, &overrides);
            Ok(RigSettingsPlan {
                rig_id,
                scenario_ids,
                settings,
            })
        })
        .collect::<Result<_>>()?;
    Ok(BenchPlan {
        preset: args.preset.clone(),
        iterations: args.iterations,
        rigs,
    })
}
