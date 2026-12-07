use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::Value;

use homeboy::core::defaults::{self, Defaults};
use homeboy::core::placement_policy;

use super::CmdResult;

#[derive(Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Display configuration (merged defaults + file)
    #[command(visible_alias = "get")]
    Show {
        /// Show only built-in defaults (ignore homeboy.json)
        #[arg(long)]
        builtin: bool,
        /// JSON pointer or dotted path (e.g. /retention or retention.limit)
        pointer: Option<String>,
    },
    /// Set a configuration value at a JSON pointer path
    Set {
        /// JSON pointer or dotted path (e.g. /retention/limit or retention.limit)
        pointer: String,
        /// Value to set (JSON)
        value: String,
        /// Treat value as a literal string instead of parsing it as JSON
        #[arg(long)]
        string: bool,
    },
    /// Remove a configuration value at a JSON pointer path
    Remove {
        /// JSON pointer or dotted path (e.g. /retention/limit or retention.limit)
        pointer: String,
    },
    /// Reset configuration to built-in defaults (deletes homeboy.json)
    Reset,
    /// Show the path to homeboy.json
    Path,
}

#[derive(Debug, Serialize)]
pub struct ConfigOutput {
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defaults: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exists: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pointer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deleted: Option<bool>,
    /// `config remove` dropped a key the typed config no longer knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    retired: Option<bool>,
    /// Pointers present in `homeboy.json` that the normalized save dropped or
    /// rewrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    retired_keys: Option<Vec<String>>,
    /// Effective host placement policy and the layer it came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    placement_policy: Option<Value>,
}

pub fn run(args: ConfigArgs) -> CmdResult<ConfigOutput> {
    match args.command {
        ConfigCommand::Show { builtin, pointer } => show(builtin, pointer.as_deref()),
        ConfigCommand::Set {
            pointer,
            value,
            string,
        } => set(&pointer, &value, string),
        ConfigCommand::Remove { pointer } => remove(&pointer),
        ConfigCommand::Reset => reset(),
        ConfigCommand::Path => path(),
    }
}

pub(crate) fn is_read(args: &ConfigArgs) -> bool {
    matches!(args.command, ConfigCommand::Show { .. })
}

fn show(builtin: bool, pointer: Option<&str>) -> CmdResult<ConfigOutput> {
    if let Some(pointer) = pointer {
        return show_pointer(builtin, pointer);
    }

    if builtin {
        let mut defaults = defaults_value(&defaults::Defaults::default())?;
        elide_large_install_scripts(&mut defaults, "/install_methods", " --builtin");
        Ok((
            ConfigOutput {
                command: "config.show".to_string(),
                defaults: Some(defaults),
                config: None,
                path: None,
                exists: None,
                pointer: None,
                value: None,
                source: None,
                deleted: None,
                retired: None,
                retired_keys: None,
                placement_policy: None,
            },
            0,
        ))
    } else {
        let config = defaults::load_config_for_read()?;
        let mut config = redacted_config_value(&config)?;
        elide_large_install_scripts(&mut config, "/defaults/install_methods", "");
        let placement_policy = placement_policy::resolve();
        config["placement"]["local"] = serde_json::to_value(placement_policy.local)?;
        Ok((
            ConfigOutput {
                command: "config.show".to_string(),
                config: Some(config),
                defaults: None,
                path: None,
                exists: None,
                pointer: None,
                value: None,
                source: None,
                deleted: None,
                retired: None,
                retired_keys: None,
                placement_policy: Some(serde_json::to_value(placement_policy)?),
            },
            0,
        ))
    }
}

/// Threshold, in characters, above which an `upgrade_command` install script
/// is considered too large to usefully appear inline in an unscoped `config
/// show`. Short one-liners (e.g. `brew update && brew upgrade homeboy`) stay
/// inline; the multi-line source build script does not.
const INSTALL_SCRIPT_ELISION_THRESHOLD: usize = 200;

/// Replace long, embedded install/upgrade shell scripts with a short summary
/// in an unscoped `config show` dump.
///
/// `config show` (no pointer) is the natural first command an operator runs
/// to inspect state, but `defaults.install_methods` carries a multi-line
/// source-build script that otherwise dominates the
/// output and buries the settings people actually came to read (#13635). A
/// pointer read of a specific `upgrade_command` still returns the full
/// script verbatim — nothing here changes what data exists, only what an
/// unscoped dump shows by default.
fn elide_large_install_scripts(
    root: &mut Value,
    install_methods_pointer: &str,
    builtin_flag: &str,
) {
    let Some(methods) = root
        .pointer_mut(install_methods_pointer)
        .and_then(Value::as_object_mut)
    else {
        return;
    };

    for (key, method) in methods.iter_mut() {
        let Some(method) = method.as_object_mut() else {
            continue;
        };
        let Some(command) = method.get("upgrade_command").and_then(Value::as_str) else {
            continue;
        };
        if command.chars().count() <= INSTALL_SCRIPT_ELISION_THRESHOLD && !command.contains('\n') {
            continue;
        }

        let chars = command.chars().count();
        let elided = format!(
            "[{chars} chars omitted; run `homeboy config show{builtin_flag} /defaults/install_methods/{key}/upgrade_command` to view the full script]"
        );
        method.insert("upgrade_command".to_string(), Value::String(elided));
    }
}

fn defaults_value(defaults: &Defaults) -> homeboy::core::Result<Value> {
    serde_json::to_value(defaults).map_err(|error| {
        homeboy::core::Error::internal_unexpected(format!(
            "Failed to serialize built-in defaults: {error}"
        ))
    })
}

fn show_pointer(builtin: bool, pointer: &str) -> CmdResult<ConfigOutput> {
    let pointer = homeboy::core::config::config_pointer(pointer)?;

    let (config, file_value) = if builtin {
        (
            serde_json::to_value(defaults::HomeboyConfig::default()).map_err(|error| {
                homeboy::core::Error::internal_unexpected(format!(
                    "Failed to serialize built-in config: {error}"
                ))
            })?,
            None,
        )
    } else {
        let (config, file_value) = defaults::load_config_and_file_value_for_read(&pointer)?;
        (redacted_config_value(&config)?, file_value)
    };
    let mut config = config;
    let host_policy = (!builtin && is_placement_pointer(&pointer))
        .then(placement_policy::resolve)
        .filter(|policy| {
            matches!(
                policy.source,
                placement_policy::PlacementPolicySource::HostPolicy { .. }
            )
        });
    if let Some(policy) = &host_policy {
        config["placement"]["local"] = serde_json::to_value(policy.local)?;
    }
    let value = homeboy::core::config::get_json_pointer(&config, &pointer)?
        .cloned()
        .ok_or_else(|| missing_pointer_error(&config, &pointer))?;
    let source = if host_policy.is_some() {
        "host_policy"
    } else if !builtin && file_value.is_some() {
        "file"
    } else {
        "builtin"
    };
    let path = match (&host_policy, source) {
        (
            Some(placement_policy::EffectivePlacementPolicy {
                source: placement_policy::PlacementPolicySource::HostPolicy { path },
                ..
            }),
            _,
        ) => Some(path.clone()),
        (_, "file") => Some(defaults::config_path()?),
        _ => None,
    };

    Ok((
        ConfigOutput {
            command: "config.show".to_string(),
            config: None,
            defaults: None,
            path,
            exists: None,
            pointer: Some(pointer),
            value: Some(value),
            source: Some(source.to_string()),
            deleted: None,
            retired: None,
            retired_keys: None,
            placement_policy: None,
        },
        0,
    ))
}

fn is_placement_pointer(pointer: &str) -> bool {
    pointer == "/placement" || pointer == placement_policy::PLACEMENT_LOCAL_POINTER
}

fn missing_pointer_error(config: &Value, pointer: &str) -> homeboy::core::Error {
    let suggestions = nearby_pointer_paths(config, pointer);
    let mut error = homeboy::core::Error::config_missing_key(pointer, None);
    if !suggestions.is_empty() {
        error = error.with_hint(format!("Nearby valid paths: {}", suggestions.join(", ")));
    }
    error
}

fn nearby_pointer_paths(config: &Value, pointer: &str) -> Vec<String> {
    let parent = pointer
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("");
    let Ok(Some(parent)) = homeboy::core::config::get_json_pointer(config, parent) else {
        return Vec::new();
    };

    match parent {
        Value::Object(values) => values
            .keys()
            .take(5)
            .map(|key| {
                format!(
                    "{}/{}",
                    pointer_parent_display(pointer),
                    escape_pointer_token(key)
                )
            })
            .collect(),
        Value::Array(values) => (0..values.len().min(5))
            .map(|index| format!("{}/{}", pointer_parent_display(pointer), index))
            .collect(),
        _ => Vec::new(),
    }
}

fn pointer_parent_display(pointer: &str) -> &str {
    pointer
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("")
}

fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn set(pointer: &str, value_str: &str, string: bool) -> CmdResult<ConfigOutput> {
    let pointer = homeboy::core::config::config_pointer(pointer)?;
    placement_policy::ensure_not_host_managed(&pointer)?;

    let value = parse_config_set_value(&pointer, value_str, string)?;

    // Load current config (or create default)
    let mut config = defaults::load_config();

    // Convert to JSON, set the value, convert back
    let mut config_json = serde_json::to_value(&config).map_err(|e| {
        homeboy::core::Error::internal_unexpected(format!("Failed to serialize config: {}", e))
    })?;

    let known_json = config_json.clone();

    // Navigate to the pointer location and set the value
    homeboy::core::config::set_json_pointer(&mut config_json, &pointer, value.clone())?;

    // Convert back to HomeboyConfig
    config = serde_json::from_value(config_json).map_err(|e| {
        homeboy::core::Error::validation_invalid_json(
            e,
            Some("deserialize config".to_string()),
            None,
        )
    })?;

    // The typed model silently drops keys it does not know; refuse to report
    // success for a value that would not be saved.
    let round_trip = serde_json::to_value(&config).map_err(|e| {
        homeboy::core::Error::internal_unexpected(format!("Failed to serialize config: {}", e))
    })?;
    let stored = homeboy::core::config::get_json_pointer(&round_trip, &pointer)?;
    // Empty values (`null`, `{}`, `[]`) serialize as absent on skip-if-empty fields.
    if stored != Some(&value) && !(stored.is_none() && is_empty_value(&value)) {
        return Err(unknown_key_error(&known_json, &pointer));
    }

    let file_before = defaults::config_file_value("");
    // Save the config
    defaults::save_config(&config)?;
    let retired_keys = dropped_file_keys(file_before.as_ref(), &round_trip, &pointer);
    let redacted_config = redacted_config_value(&config)?;

    Ok((
        ConfigOutput {
            command: "config.set".to_string(),
            config: Some(redacted_config),
            defaults: None,
            path: None,
            exists: None,
            pointer: Some(pointer),
            value: Some(value),
            source: None,
            deleted: None,
            retired: None,
            retired_keys,
            placement_policy: None,
        },
        0,
    ))
}

fn parse_config_set_value(
    pointer: &str,
    value_str: &str,
    string: bool,
) -> homeboy::core::Result<Value> {
    if string {
        return Ok(Value::String(value_str.to_string()));
    }

    serde_json::from_str(value_str).map_err(|e| {
        let mut err = homeboy::core::Error::validation_invalid_json(
            e,
            Some("parse config set value".to_string()),
            Some(value_str.chars().take(200).collect::<String>()),
        );

        if looks_like_unquoted_string(value_str) {
            let json_string = serde_json::to_string(value_str).unwrap_or_else(|_| "\"...\"".to_string());
            err = err
                .with_hint(format!(
                    "String config values must be JSON strings. Try: homeboy config set {} '{}'",
                    pointer, json_string
                ))
                .with_hint(format!(
                    "Or pass --string to store the value literally: homeboy config set {} {} --string",
                    pointer, value_str
                ));
        }

        err
    })
}

fn looks_like_unquoted_string(value_str: &str) -> bool {
    let value = value_str.trim();
    if value.is_empty() {
        return false;
    }

    let Some(first) = value.chars().next() else {
        return false;
    };

    first.is_ascii_alphabetic() || first == '_' || first == '/' || first == '~'
}

fn remove(pointer: &str) -> CmdResult<ConfigOutput> {
    let pointer = homeboy::core::config::config_pointer(pointer)?;
    placement_policy::ensure_not_host_managed(&pointer)?;

    // Load current config
    let mut config = defaults::load_config();

    // Convert to JSON
    let mut config_json = serde_json::to_value(&config).map_err(|e| {
        homeboy::core::Error::internal_unexpected(format!("Failed to serialize config: {}", e))
    })?;

    let file_before = defaults::config_file_value("");

    // Remove the value at the pointer. A key absent from the typed model but
    // still present on disk is retired: the normalized save drops it.
    let mut retired = false;
    if let Err(error) = homeboy::core::config::remove_json_pointer(&mut config_json, &pointer) {
        let on_disk = file_before
            .as_ref()
            .and_then(|file| homeboy::core::config::get_json_pointer(file, &pointer).ok()?)
            .is_some();
        if !on_disk {
            return Err(error);
        }
        retired = true;
    }

    // Convert back to HomeboyConfig
    config = serde_json::from_value(config_json).map_err(|e| {
        homeboy::core::Error::validation_invalid_json(
            e,
            Some("deserialize config".to_string()),
            None,
        )
    })?;
    // Save the config
    defaults::save_config(&config)?;
    let saved = serde_json::to_value(&config).map_err(|e| {
        homeboy::core::Error::internal_unexpected(format!("Failed to serialize config: {}", e))
    })?;
    let retired_keys = dropped_file_keys(file_before.as_ref(), &saved, &pointer);
    let redacted_config = redacted_config_value(&config)?;

    Ok((
        ConfigOutput {
            command: "config.remove".to_string(),
            config: Some(redacted_config),
            defaults: None,
            path: None,
            exists: None,
            pointer: Some(pointer),
            value: None,
            source: None,
            deleted: None,
            retired: retired.then_some(true),
            retired_keys,
            placement_policy: None,
        },
        0,
    ))
}

fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

fn unknown_key_error(config: &Value, pointer: &str) -> homeboy::core::Error {
    let suggestions = nearby_pointer_paths(config, pointer);
    let mut error = homeboy::core::Error::validation_invalid_argument(
        "pointer",
        format!("Unknown config key {pointer}"),
        None,
        None,
    );
    if !suggestions.is_empty() {
        error = error.with_hint(format!("Nearby valid paths: {}", suggestions.join(", ")));
    }
    error
}

/// Leaf pointers present in the on-disk file before a save but absent from
/// the saved config, excluding the pointer the command itself targeted.
fn dropped_file_keys(file: Option<&Value>, saved: &Value, target: &str) -> Option<Vec<String>> {
    fn walk(
        file: &Value,
        saved: Option<&Value>,
        prefix: &str,
        target: &str,
        out: &mut Vec<String>,
    ) {
        if prefix == target {
            return;
        }
        match (file, saved) {
            (Value::Object(file_map), Some(Value::Object(saved_map))) => {
                for (key, value) in file_map {
                    let child = format!("{prefix}/{}", escape_pointer_token(key));
                    walk(value, saved_map.get(key), &child, target, out);
                }
            }
            (_, Some(_)) => {}
            (_, None) => out.push(prefix.to_string()),
        }
    }

    let mut out = Vec::new();
    walk(file?, Some(saved), "", target, &mut out);
    (!out.is_empty()).then_some(out)
}

fn redacted_config_value(config: &defaults::HomeboyConfig) -> homeboy::core::Result<Value> {
    let mut value = serde_json::to_value(config).map_err(|e| {
        homeboy::core::Error::internal_unexpected(format!("Failed to serialize config: {}", e))
    })?;

    if let Some(secrets) = value
        .pointer_mut("/agent_task/secrets")
        .and_then(Value::as_object_mut)
    {
        for source in secrets.values_mut() {
            if let Some(source) = source.as_object_mut() {
                if source.contains_key("value") {
                    source.insert("value".to_string(), Value::String("[redacted]".to_string()));
                }
            }
        }
    }

    Ok(value)
}

fn reset() -> CmdResult<ConfigOutput> {
    let deleted = defaults::reset_config()?;

    Ok((
        ConfigOutput {
            command: "config.reset".to_string(),
            config: None,
            defaults: Some(defaults_value(&defaults::Defaults::default())?),
            path: Some(defaults::config_path()?),
            exists: None,
            pointer: None,
            value: None,
            source: None,
            deleted: Some(deleted),
            retired: None,
            retired_keys: None,
            placement_policy: None,
        },
        0,
    ))
}

fn path() -> CmdResult<ConfigOutput> {
    let path = defaults::config_path()?;
    let exists = defaults::config_exists();

    Ok((
        ConfigOutput {
            command: "config.path".to_string(),
            config: None,
            defaults: None,
            path: Some(path),
            exists: Some(exists),
            pointer: None,
            value: None,
            source: None,
            deleted: None,
            retired: None,
            retired_keys: None,
            placement_policy: None,
        },
        0,
    ))
}

// JSON pointer operations (set_json_pointer, remove_json_pointer) are in
// homeboy::core::config — no local implementations needed.

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn config_set_value_parses_json_unless_string_mode_and_hints_on_bare_strings() {
        assert_eq!(
            parse_config_set_value("/settings/provider", "example", true)
                .expect("literal string value"),
            Value::String("example".to_string())
        );
        assert_eq!(
            parse_config_set_value("/defaults/deploy/scp_flags", "[]", false)
                .expect("json array value"),
            Value::Array(Vec::new())
        );

        let err = parse_config_set_value("/settings/provider", "example", false)
            .expect_err("bare string should not parse as JSON");
        let hints = err
            .hints
            .iter()
            .map(|hint| hint.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(hints.contains("'\"example\"'"));
        assert!(hints.contains("--string"));
    }

    #[test]
    fn config_get_is_a_read_only_alias_for_show() {
        let cli = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "config",
            "get",
            "/agent_task/default_backend",
        ])
        .expect("config get parses");
        let crate::cli_surface::Commands::Config(args) = cli.command else {
            panic!("config get must select the config command");
        };

        assert!(is_read(&args));
    }

    /// Reading one configured value must not require a JSON parser or a
    /// JSON-pointer spelling. `config get retention` is the operator question
    /// from #14755.
    #[test]
    fn config_get_returns_one_value_by_dotted_path() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let (subtree, _) = show(false, Some("retention")).expect("dotted retention subtree");
            let value = subtree.value.clone().expect("retention subtree");
            assert!(
                value
                    .get("reconstructable_artifact_reserve_bytes")
                    .is_some(),
                "retention subtree must include the reserve: {value}"
            );
            assert_eq!(subtree.pointer.as_deref(), Some("/retention"));

            let (leaf, _) = show(
                false,
                Some("retention.reconstructable_artifact_reserve_bytes"),
            )
            .expect("dotted reserve path");
            assert_eq!(
                leaf.value,
                Some(serde_json::json!(20 * 1024 * 1024 * 1024u64))
            );
            assert_eq!(
                leaf.pointer.as_deref(),
                Some("/retention/reconstructable_artifact_reserve_bytes")
            );

            let (pointer, _) = show(false, Some("/retention"))
                .expect("json pointer still selects the same subtree");
            assert_eq!(pointer.value, subtree.value);
        });
    }

    #[test]
    fn missing_pointer_is_typed_and_lists_nearby_paths() {
        let config = serde_json::json!({
            "notifications": { "default_transport": "sample" },
        });

        let error = missing_pointer_error(&config, "/notifications/default_transprot");

        assert_eq!(
            error.code,
            homeboy::core::error::ErrorCode::ConfigMissingKey
        );
        assert_eq!(error.details["key"], "/notifications/default_transprot");
        assert!(
            error
                .hints
                .iter()
                .any(|hint| hint.message.contains("/notifications/default_transport")),
            "missing-pointer guidance must name a nearby valid path: {error:?}"
        );
    }

    #[test]
    fn pointer_read_redacts_secret_values() {
        let config: defaults::HomeboyConfig = serde_json::from_value(serde_json::json!({
            "agent_task": {
                "secrets": {
                    "api_token": { "source": "literal", "value": "secret" }
                }
            }
        }))
        .expect("config with secret");
        let redacted = redacted_config_value(&config).expect("redact config");

        assert_eq!(
            homeboy::core::config::get_json_pointer(
                &redacted,
                "/agent_task/secrets/api_token/value"
            )
            .expect("valid pointer"),
            Some(&serde_json::json!("[redacted]"))
        );
    }

    #[test]
    fn pointer_read_reports_file_and_builtin_ownership() {
        homeboy::core::test_support::with_isolated_home(|home| {
            let path = home.path().join(".config/homeboy/homeboy.json");
            std::fs::create_dir_all(path.parent().expect("config parent")).expect("config dir");
            std::fs::write(
                path,
                r#"{"notifications":{"default_transport":"sample.run-completion"}}"#,
            )
            .expect("config file");

            let (file, _) = show_pointer(false, "/notifications/default_transport")
                .expect("file-backed pointer read");
            assert_eq!(file.source.as_deref(), Some("file"));
            assert!(file.path.is_some());
            assert_eq!(file.value, Some(serde_json::json!("sample.run-completion")));

            let (builtin, _) = show_pointer(false, "/defaults/deploy/scp_flags")
                .expect("builtin-backed pointer read");
            assert_eq!(builtin.source.as_deref(), Some("builtin"));
            assert_eq!(builtin.path, None);

            let (builtin_only, _) =
                show_pointer(true, "/defaults/deploy/scp_flags").expect("builtin pointer read");
            assert_eq!(builtin_only.source.as_deref(), Some("builtin"));
            assert_eq!(builtin_only.path, None);
        });
    }

    /// #20347: `set` and `remove` answer from the file, not only the typed
    /// model — unknown keys are rejected and retired keys can be removed.
    #[test]
    fn set_and_remove_reject_unknown_keys_and_drop_retired_ones() {
        enum Op {
            Set(&'static str, &'static str),
            Remove(&'static str),
        }
        struct Case {
            name: &'static str,
            op: Op,
            ok: bool,
            retired: Option<bool>,
            // (pointer, expected value on disk; None = absent)
            disk: Option<(&'static str, Option<Value>)>,
        }
        let initial =
            r#"{"notifications":{"default_transport":"sample"},"zz_retired":{"key":true}}"#;
        let cases = [
            Case {
                name: "unknown set fails and writes nothing",
                op: Op::Set("/zz_test/key", "\"val\""),
                ok: false,
                retired: None,
                disk: None,
            },
            Case {
                name: "retired remove succeeds and drops the key",
                op: Op::Remove("/zz_retired/key"),
                ok: true,
                retired: Some(true),
                disk: Some(("/zz_retired", None)),
            },
            Case {
                name: "absent remove is still not found",
                op: Op::Remove("/zz_missing/key"),
                ok: false,
                retired: None,
                disk: None,
            },
            Case {
                name: "known set still works",
                op: Op::Set("/notifications/default_transport", "\"other\""),
                ok: true,
                retired: None,
                disk: Some((
                    "/notifications/default_transport",
                    Some(serde_json::json!("other")),
                )),
            },
            Case {
                name: "empty value on a skip-if-empty field is accepted",
                op: Op::Set("/github_hosts", "{}"),
                ok: true,
                retired: None,
                disk: Some(("/github_hosts", None)),
            },
            Case {
                name: "known remove still works",
                op: Op::Remove("/notifications/default_transport"),
                ok: true,
                retired: None,
                disk: Some(("/notifications/default_transport", None)),
            },
        ];

        for case in cases {
            homeboy::core::test_support::with_isolated_home(|home| {
                let path = home.path().join(".config/homeboy/homeboy.json");
                std::fs::create_dir_all(path.parent().expect("config parent")).expect("config dir");
                std::fs::write(&path, initial).expect("config file");

                let result = match case.op {
                    Op::Set(pointer, value) => set(pointer, value, false),
                    Op::Remove(pointer) => remove(pointer),
                };
                let on_disk = std::fs::read_to_string(&path).expect("read config");

                match result {
                    Ok((output, _)) => {
                        assert!(case.ok, "{}: expected failure", case.name);
                        assert_eq!(output.retired, case.retired, "{}", case.name);
                        if case.ok && case.name.starts_with("known") {
                            assert_eq!(
                                output.retired_keys,
                                Some(vec!["/zz_retired".to_string()]),
                                "{}: save reports the retired key it dropped",
                                case.name
                            );
                        }
                    }
                    Err(error) => {
                        assert!(!case.ok, "{}: unexpected error {error:?}", case.name);
                        assert_eq!(on_disk, initial, "{}: file must be untouched", case.name);
                        if let Op::Set(pointer, _) = case.op {
                            assert!(
                                error
                                    .message
                                    .contains(&format!("Unknown config key {pointer}")),
                                "{}: {error:?}",
                                case.name
                            );
                        }
                    }
                }

                if let Some((pointer, expected)) = &case.disk {
                    let file: Value = serde_json::from_str(&on_disk).expect("parse config");
                    assert_eq!(
                        file.pointer(pointer).cloned(),
                        *expected,
                        "{}: disk value at {pointer}",
                        case.name
                    );
                }
            });
        }
    }

    /// #13635: an unscoped `config show` keeps the multi-line binary-upgrade
    /// and source-build scripts out of the output, so settings like
    /// `agent_task`/`notifications`/`placement` stay readable.
    #[test]
    fn unscoped_show_elides_large_install_scripts_but_keeps_real_settings_readable() {
        homeboy::core::test_support::with_isolated_home(|_| {
            let (output, _) = show(false, None).expect("unscoped config show");
            let config = output.config.expect("merged config value");

            // Real settings the user actually came to read remain intact.
            assert!(
                config.get("agent_task").is_some(),
                "agent_task settings must still be present: {config}"
            );
            assert!(
                config.get("notifications").is_some(),
                "notifications settings must still be present: {config}"
            );
            assert!(
                config.get("placement").is_some(),
                "placement settings must still be present: {config}"
            );

            // The large embedded source-build script does not dominate the
            // output.
            let source_script = config
                .pointer("/defaults/install_methods/source/upgrade_command")
                .and_then(Value::as_str)
                .expect("source upgrade_command present");
            // Release upgrades run the embedded canonical installer, so the
            // binary method carries no configurable script.
            assert!(config
                .pointer("/defaults/install_methods/binary/upgrade_command")
                .is_none());
            assert!(
                source_script.len() < INSTALL_SCRIPT_ELISION_THRESHOLD + 200,
                "source upgrade_command should be elided in an unscoped dump: {source_script}"
            );
            assert!(!source_script.contains('\n'));

            // The elision must not silently discard data: it names the exact
            // pointer that returns the real script.
            assert!(source_script.contains("/defaults/install_methods/source/upgrade_command"));

            // A short, unmodified one-liner install command stays inline.
            let homebrew_script = config
                .pointer("/defaults/install_methods/homebrew/upgrade_command")
                .and_then(Value::as_str)
                .expect("homebrew upgrade_command present");
            assert_eq!(homebrew_script, "brew update && brew upgrade homeboy");

            // Overall output shrinks dramatically now that the scripts are elided.
            let serialized = serde_json::to_string(&config).expect("serialize config");
            assert!(
                serialized.len() < 4000,
                "unscoped config show should be readable, got {} bytes",
                serialized.len()
            );

            // An explicit pointer read still returns the full script: eliding
            // only changes what an unscoped dump shows by default.
            let (explicit, _) =
                show_pointer(false, "/defaults/install_methods/source/upgrade_command")
                    .expect("explicit pointer read of the install script");
            let full_script = explicit.value.expect("script value");
            let full_script = full_script.as_str().expect("script string");
            assert!(
                full_script.contains('\n'),
                "full script must remain multi-line"
            );
            assert!(full_script.len() > INSTALL_SCRIPT_ELISION_THRESHOLD);
        });
    }
}
