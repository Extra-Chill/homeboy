use std::collections::HashMap;
use std::env;
use std::fs;

use base64::Engine;
use homeboy_core::defaults::{self, AgentTaskSecretSource};
use homeboy_core::keychain;
use homeboy_core::secret_env_plan::{
    resolve_secret_env_names, SecretEnvPlan, SecretEnvValueProvider,
};
use homeboy_core::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskSecretResolutionError {
    pub missing_secret_env: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSecretEnvStatus {
    pub name: String,
    pub configured: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<AgentTaskSecretEnvSourceStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSecretEnvSourceStatus {
    pub origin: String,
    pub source: String,
    pub configured: bool,
}

pub fn resolve_secret_env(
    names: &[String],
) -> Result<Vec<(String, String)>, AgentTaskSecretResolutionError> {
    resolve_secret_env_with_config(names, &AgentTaskSecretConfig::load())
}

pub fn resolve_secret_env_plan(
    plan: &SecretEnvPlan,
) -> Result<Vec<(String, String)>, AgentTaskSecretResolutionError> {
    resolve_secret_env(&plan.secret_env_names())
}

pub fn secret_env_status(names: &[String]) -> Vec<AgentTaskSecretEnvStatus> {
    secret_env_status_with_config(names, &AgentTaskSecretConfig::load())
}

pub fn map_secret_to_env(
    name: &str,
    env_var: Option<&str>,
) -> homeboy_core::Result<AgentTaskSecretEnvStatus> {
    let mut config = AgentTaskSecretConfig::load();
    config.secrets.insert(
        name.to_string(),
        AgentTaskSecretSource {
            source: "env".to_string(),
            env_var: env_var.map(str::to_string),
            path: None,
            scope: None,
            name: None,
            field: None,
            fallback_fields: Vec::new(),
            value: None,
        },
    );
    config.save()?;
    Ok(secret_env_status_with_config(&[name.to_string()], &config)
        .into_iter()
        .next()
        .expect("single status"))
}

pub fn set_config_secret(
    name: &str,
    value: &str,
) -> homeboy_core::Result<AgentTaskSecretEnvStatus> {
    let mut config = AgentTaskSecretConfig::load();
    config.secrets.insert(
        name.to_string(),
        AgentTaskSecretSource {
            source: "config".to_string(),
            env_var: None,
            path: None,
            scope: None,
            name: None,
            field: None,
            fallback_fields: Vec::new(),
            value: Some(value.to_string()),
        },
    );
    config.save()?;
    Ok(secret_env_status_with_config(&[name.to_string()], &config)
        .into_iter()
        .next()
        .expect("single status"))
}

pub fn set_keychain_secret(
    name: &str,
    value: &str,
    scope: Option<&str>,
    keychain_name: Option<&str>,
) -> homeboy_core::Result<AgentTaskSecretEnvStatus> {
    let scope = scope.unwrap_or("agent-task");
    let keychain_name = keychain_name.unwrap_or(name);
    keychain::set(scope, keychain_name, value)?;

    let mut config = AgentTaskSecretConfig::load();
    config.secrets.insert(
        name.to_string(),
        AgentTaskSecretSource {
            source: "keychain".to_string(),
            env_var: None,
            path: None,
            scope: Some(scope.to_string()),
            name: Some(keychain_name.to_string()),
            field: None,
            fallback_fields: Vec::new(),
            value: None,
        },
    );
    config.save()?;
    Ok(secret_env_status_with_config(&[name.to_string()], &config)
        .into_iter()
        .next()
        .expect("single status"))
}

pub fn set_keychain_bundle(
    bundle: &str,
    value: &str,
    scope: Option<&str>,
    keychain_name: Option<&str>,
) -> homeboy_core::Result<String> {
    let _: Value = serde_json::from_str(value).map_err(|error| {
        Error::validation_invalid_argument(
            "value",
            format!("agent-task keychain bundle value must be JSON: {error}"),
            None,
            None,
        )
    })?;
    let scope = scope.unwrap_or("agent-task");
    let keychain_name = keychain_name.unwrap_or(bundle);
    keychain::set(scope, keychain_name, value)?;
    Ok(keychain_name.to_string())
}

pub fn map_secret_to_keychain_bundle(
    name: &str,
    bundle: &str,
    field: &str,
    scope: Option<&str>,
    keychain_name: Option<&str>,
) -> homeboy_core::Result<AgentTaskSecretEnvStatus> {
    let mut config = AgentTaskSecretConfig::load();
    config.secrets.insert(
        name.to_string(),
        AgentTaskSecretSource {
            source: "keychain-bundle".to_string(),
            env_var: None,
            path: None,
            scope: Some(scope.unwrap_or("agent-task").to_string()),
            name: Some(keychain_name.unwrap_or(bundle).to_string()),
            field: Some(field.to_string()),
            fallback_fields: Vec::new(),
            value: None,
        },
    );
    config.save()?;
    Ok(AgentTaskSecretEnvStatus {
        name: name.to_string(),
        configured: true,
        source: "keychain-bundle".to_string(),
        alternatives: Vec::new(),
    })
}

pub fn remove_secret_mapping(
    name: &str,
    remove_keychain: bool,
) -> homeboy_core::Result<AgentTaskSecretEnvStatus> {
    let mut config = AgentTaskSecretConfig::load();
    let source = config.secrets.remove(name);
    config.save()?;

    if remove_keychain {
        if let Some(source) = source.filter(|source| source.source == "keychain") {
            keychain::remove(
                source.scope.as_deref().unwrap_or("agent-task"),
                source.name.as_deref().unwrap_or(name),
            )?;
        }
    }

    Ok(secret_env_status_with_config(&[name.to_string()], &config)
        .into_iter()
        .next()
        .expect("single status"))
}

pub fn validate_secret_env(names: &[String]) -> Result<(), AgentTaskSecretResolutionError> {
    resolve_secret_env(names).map(|_| ())
}

/// Resolve secret env names from configured agent-task sources only.
///
/// The ambient process environment is deliberately not a source: this is the
/// resolver a daemon uses to materialize a `step`, and the daemon's own
/// environment must never become credential authority for the work it runs.
pub fn resolve_configured_secret_env(
    names: &[String],
) -> Result<Vec<(String, String)>, AgentTaskSecretResolutionError> {
    // A long-lived daemon must see secrets changed by other processes.
    let config = AgentTaskSecretConfig {
        secrets: defaults::load_config_for_read()
            .unwrap_or_default()
            .agent_task
            .secrets,
    };
    let mut bundle_cache = HashMap::new();
    resolve_secret_env_names(
        names.iter().cloned(),
        vec![SecretEnvValueProvider::new("agent-task", move |name| {
            config
                .secrets
                .get(name)
                .and_then(|source| resolve_secret_source(source, name, &mut bundle_cache))
        })],
        "missing required agent-task secret env",
    )
    .map(|resolution| resolution.env)
    .map_err(|error| AgentTaskSecretResolutionError {
        missing_secret_env: error.missing_secret_env,
        message: error.message,
    })
}

fn secret_env_status_with_config(
    names: &[String],
    config: &AgentTaskSecretConfig,
) -> Vec<AgentTaskSecretEnvStatus> {
    let mut bundle_cache = HashMap::new();
    names
        .iter()
        .map(|name| {
            let source_status =
                resolve_secret_source_status(name, config.secrets.get(name), &mut bundle_cache);
            AgentTaskSecretEnvStatus {
                name: name.clone(),
                configured: source_status.configured,
                source: source_status.source,
                alternatives: source_status.alternatives,
            }
        })
        .collect()
}

struct ResolvedSecretSourceStatus {
    configured: bool,
    source: String,
    alternatives: Vec<AgentTaskSecretEnvSourceStatus>,
}

fn resolve_secret_env_with_config(
    names: &[String],
    config: &AgentTaskSecretConfig,
) -> Result<Vec<(String, String)>, AgentTaskSecretResolutionError> {
    let mut bundle_cache = HashMap::new();
    resolve_secret_env_names(
        names.iter().cloned(),
        vec![
            SecretEnvValueProvider::new("env", |name| env::var(name).ok()),
            SecretEnvValueProvider::new("agent-task", move |name| {
                config
                    .secrets
                    .get(name)
                    .and_then(|source| resolve_secret_source(source, name, &mut bundle_cache))
            }),
        ],
        "missing required agent-task secret env",
    )
    .map(|resolution| resolution.env)
    .map_err(|error| AgentTaskSecretResolutionError {
        missing_secret_env: error.missing_secret_env,
        message: error.message,
    })
}

fn resolve_secret_source_status(
    name: &str,
    configured_source: Option<&AgentTaskSecretSource>,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> ResolvedSecretSourceStatus {
    let direct_env = env::var(name).is_ok();
    let configured = configured_source
        .map(|source| redacted_source_status("agent-task-config", source, name, bundle_cache));

    let configured_status = configured.clone();
    let mut entries = Vec::new();
    entries.push(AgentTaskSecretEnvSourceStatus {
        origin: "process-env".to_string(),
        source: "env".to_string(),
        configured: direct_env,
    });
    if let Some(status) = configured {
        entries.push(status);
    }

    let selected_index = entries.iter().position(|entry| entry.configured);
    let source = selected_index
        .map(|index| entries[index].source.clone())
        .unwrap_or_else(|| "missing".to_string());
    let alternatives = entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let is_selected = Some(index) == selected_index;
            if is_selected || (entry.origin == "process-env" && !entry.configured) {
                None
            } else {
                Some(entry)
            }
        })
        .collect();

    // Keep the resolution order aligned with resolve_secret_source.
    let configured = direct_env
        || configured_status
            .as_ref()
            .is_some_and(|status| status.configured);

    ResolvedSecretSourceStatus {
        configured,
        source,
        alternatives,
    }
}

fn redacted_source_status(
    origin: &str,
    source: &AgentTaskSecretSource,
    requested_name: &str,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> AgentTaskSecretEnvSourceStatus {
    AgentTaskSecretEnvSourceStatus {
        origin: origin.to_string(),
        source: source.source.clone(),
        configured: resolve_secret_source(source, requested_name, bundle_cache).is_some(),
    }
}

/// In-memory view of the secret mappings stored in the global config at
/// `/agent_task/secrets`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AgentTaskSecretConfig {
    secrets: HashMap<String, AgentTaskSecretSource>,
}

impl AgentTaskSecretConfig {
    fn load() -> Self {
        Self {
            secrets: defaults::load_config().agent_task.secrets,
        }
    }

    fn save(&self) -> homeboy_core::Result<()> {
        let mut config = defaults::load_config();
        config.agent_task.secrets = self.secrets.clone();
        defaults::save_config(&config)
    }
}

fn resolve_secret_source(
    source: &AgentTaskSecretSource,
    requested_name: &str,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> Option<String> {
    match source.source.as_str() {
        "config" => source.value.clone(),
        "env" => env::var(source.env_var.as_deref().unwrap_or(requested_name)).ok(),
        "json-file" => resolve_secret_source_json_file(source, requested_name, bundle_cache),
        "json-file-jwt-expiration" => {
            resolve_secret_source_json_file_jwt_expiration(source, requested_name, bundle_cache)
        }
        "keychain" => keychain::get(
            source.scope.as_deref().unwrap_or("agent-task"),
            source.name.as_deref().unwrap_or(requested_name),
        )
        .ok()
        .flatten(),
        "keychain-bundle" => {
            resolve_secret_source_keychain_bundle(source, requested_name, bundle_cache)
        }
        _ => None,
    }
}

fn resolve_secret_source_json_file(
    source: &AgentTaskSecretSource,
    requested_name: &str,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> Option<String> {
    let raw_path = source.path.as_deref()?;
    let path = shellexpand::tilde(raw_path).to_string();
    let bundle = bundle_cache
        .entry(format!("json-file\0{path}"))
        .or_insert_with(|| {
            fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        })
        .as_ref()?;
    let field = source.field.as_deref().unwrap_or(requested_name);
    bundle_field_value(bundle, field)
        .or_else(|| {
            source
                .fallback_fields
                .iter()
                .find_map(|fallback| bundle_field_value(bundle, fallback))
        })
        .or_else(|| source.value.clone())
}

fn resolve_secret_source_json_file_jwt_expiration(
    source: &AgentTaskSecretSource,
    requested_name: &str,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> Option<String> {
    let token = resolve_secret_source_json_file(source, requested_name, bundle_cache)?;
    jwt_expiration(&token).or_else(|| source.value.clone())
}

fn resolve_secret_source_keychain_bundle(
    source: &AgentTaskSecretSource,
    requested_name: &str,
    bundle_cache: &mut HashMap<String, Option<Value>>,
) -> Option<String> {
    let scope = source.scope.as_deref().unwrap_or("agent-task");
    let keychain_name = source.name.as_deref().unwrap_or(requested_name);
    let cache_key = format!("{scope}\0{keychain_name}");
    let bundle = bundle_cache
        .entry(cache_key)
        .or_insert_with(|| {
            keychain::get(scope, keychain_name)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        })
        .as_ref()?;
    let field = source.field.as_deref().unwrap_or(requested_name);
    bundle_field_value(bundle, field)
}

fn bundle_field_value(bundle: &Value, field: &str) -> Option<String> {
    let mut value = bundle;
    for part in field.split('.') {
        value = value.get(part)?;
    }
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn jwt_expiration(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let value = serde_json::from_slice::<Value>(&bytes).ok()?;
    bundle_field_value(&value, "exp")
}

/// Agent-task implementation of core's secret-resolution hook.
struct AgentTaskSecretProviderImpl;

impl homeboy_core::agent_task_secret_provider::AgentTaskSecretProvider
    for AgentTaskSecretProviderImpl
{
    fn resolve_agent_task_secret_env(&self, names: &[String]) -> Vec<(String, String)> {
        resolve_secret_env(names).unwrap_or_default()
    }
}

/// Register the agent-task secret provider so core's trace secret resolution can
/// consult the agent-task secret store without depending on the agent-task
/// subsystem.
pub fn register() {
    homeboy_core::agent_task_secret_provider::register_agent_task_secret_provider(Box::new(
        AgentTaskSecretProviderImpl,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_env(name: &str) -> String {
        format!("HOMEBOY_TEST_{}_{}", name, std::process::id())
    }

    #[test]
    fn resolves_declared_secret_from_process_env() {
        let name = unique_env("DIRECT_SECRET");
        std::env::set_var(&name, "secret-value");

        let resolved = resolve_secret_env(std::slice::from_ref(&name)).expect("secret resolves");

        assert_eq!(resolved, vec![(name.clone(), "secret-value".to_string())]);
        std::env::remove_var(name);
    }

    #[test]
    fn reports_missing_declared_secret_names_without_values() {
        let name = unique_env("MISSING_SECRET");
        std::env::remove_var(&name);

        let error = resolve_secret_env(std::slice::from_ref(&name)).expect_err("secret missing");

        assert_eq!(error.missing_secret_env, vec![name.clone()]);
        assert!(error.message.contains(&name));
        assert!(!error.message.contains("secret-value"));
    }

    #[test]
    fn stores_and_resolves_declared_secret_from_global_config() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let configured_name = unique_env("CONFIG_SECRET");
            std::env::remove_var(&configured_name);

            let status = set_config_secret(&configured_name, "stored-secret-value")
                .expect("secret config saved");

            assert_eq!(status.name, configured_name);
            assert!(status.configured);
            assert_eq!(status.source, "config");

            let resolved = resolve_secret_env(std::slice::from_ref(&status.name))
                .expect("config secret resolves");
            assert_eq!(
                resolved,
                vec![(status.name, "stored-secret-value".to_string())]
            );
        });
    }

    #[test]
    fn configured_secret_resolution_sees_external_config_changes() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let name = unique_env("ROTATED_CONFIG_SECRET");
            // Saving primes the process cache with the original value.
            set_config_secret(&name, "original-value").expect("secret config saved");
            let names = std::slice::from_ref(&name);
            assert_eq!(
                resolve_configured_secret_env(names).expect("original secret resolves"),
                vec![(name.clone(), "original-value".to_string())]
            );

            // Simulate another process: bypass save_config and its cache refresh.
            let path = defaults::config_path().expect("config path");
            let mut config: Value =
                serde_json::from_str(&fs::read_to_string(&path).expect("read config"))
                    .expect("parse config");
            config["agent_task"]["secrets"][&name]["value"] =
                Value::String("rotated-value".to_string());
            fs::write(
                &path,
                serde_json::to_string(&config).expect("serialize config"),
            )
            .expect("write external config change");

            assert_eq!(
                resolve_configured_secret_env(names).expect("rotated secret resolves"),
                vec![(name.clone(), "rotated-value".to_string())]
            );
        });
    }

    #[test]
    fn maps_declared_secret_to_env_source_file() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let configured_name = unique_env("MAPPED_SECRET");
            let source_name = unique_env("MAPPED_SOURCE");
            std::env::remove_var(&configured_name);
            std::env::set_var(&source_name, "mapped-secret-value");

            let status = map_secret_to_env(&configured_name, Some(&source_name))
                .expect("secret mapping saved");

            assert_eq!(status.name, configured_name);
            assert!(status.configured);
            assert_eq!(status.source, "env");

            let resolved = resolve_secret_env(std::slice::from_ref(&status.name))
                .expect("mapped secret resolves");
            assert_eq!(
                resolved,
                vec![(status.name, "mapped-secret-value".to_string())]
            );
            std::env::remove_var(source_name);
        });
    }

    #[test]
    fn removes_declared_secret_mapping() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let configured_name = unique_env("REMOVED_SECRET");
            let source_name = unique_env("REMOVED_SOURCE");
            std::env::set_var(&source_name, "removed-secret-value");
            map_secret_to_env(&configured_name, Some(&source_name)).expect("secret mapping saved");

            let status = remove_secret_mapping(&configured_name, false).expect("mapping removed");

            assert_eq!(status.name, configured_name);
            assert!(!status.configured);
            assert_eq!(status.source, "missing");
            std::env::remove_var(source_name);
        });
    }

    #[test]
    fn resolves_keychain_bundle_fields_from_cached_bundle() {
        let source = AgentTaskSecretSource {
            source: "keychain-bundle".to_string(),
            env_var: None,
            path: None,
            scope: Some("agent-task".to_string()),
            name: Some("provider-oauth".to_string()),
            field: Some("tokens.access".to_string()),
            fallback_fields: Vec::new(),
            value: None,
        };
        let mut cache = HashMap::new();
        cache.insert(
            "agent-task\0provider-oauth".to_string(),
            Some(serde_json::json!({
                "tokens": {
                    "access": "access-token",
                    "expires": 12345,
                    "fedramp": false
                }
            })),
        );

        assert_eq!(
            resolve_secret_source(&source, "PROVIDER_ACCESS_TOKEN", &mut cache),
            Some("access-token".to_string())
        );

        let numeric_source = AgentTaskSecretSource {
            field: Some("tokens.expires".to_string()),
            ..source.clone()
        };
        assert_eq!(
            resolve_secret_source(&numeric_source, "PROVIDER_EXPIRES_AT", &mut cache),
            Some("12345".to_string())
        );

        let bool_source = AgentTaskSecretSource {
            field: Some("tokens.fedramp".to_string()),
            ..source
        };
        assert_eq!(
            resolve_secret_source(&bool_source, "PROVIDER_FEDRAMP", &mut cache),
            Some("false".to_string())
        );
    }

    #[test]
    fn maps_secret_to_keychain_bundle_without_reading_keychain() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let status = map_secret_to_keychain_bundle(
                "PROVIDER_ACCESS_TOKEN",
                "provider-oauth",
                "tokens.access",
                None,
                None,
            )
            .expect("bundle mapping saved");

            assert_eq!(status.name, "PROVIDER_ACCESS_TOKEN");
            assert!(status.configured);
            assert_eq!(status.source, "keychain-bundle");

            let config = AgentTaskSecretConfig::load();
            let source = config
                .secrets
                .get("PROVIDER_ACCESS_TOKEN")
                .expect("mapping stored");
            assert_eq!(source.source, "keychain-bundle");
            assert_eq!(source.name.as_deref(), Some("provider-oauth"));
            assert_eq!(source.field.as_deref(), Some("tokens.access"));
        });
    }

    #[test]
    fn json_file_source_uses_static_value_when_field_is_missing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        fs::write(&auth_path, serde_json::json!({ "tokens": {} }).to_string())
            .expect("write auth file");
        let source = AgentTaskSecretSource {
            source: "json-file".to_string(),
            env_var: None,
            path: Some(auth_path.to_string_lossy().to_string()),
            scope: None,
            name: None,
            field: Some("tokens.fedramp".to_string()),
            fallback_fields: Vec::new(),
            value: Some("false".to_string()),
        };
        let mut cache = HashMap::new();

        assert_eq!(
            resolve_secret_source(&source, "EXAMPLE_PROVIDER_FEDRAMP", &mut cache),
            Some("false".to_string())
        );
    }

    #[test]
    fn json_file_jwt_expiration_source_reads_exp_claim() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "alg": "none" }).to_string());
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "exp": 4102444800u64 }).to_string());
        let token = format!("{header}.{payload}.signature");
        fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": token
                }
            })
            .to_string(),
        )
        .expect("write auth file");
        let source = AgentTaskSecretSource {
            source: "json-file-jwt-expiration".to_string(),
            env_var: None,
            path: Some(auth_path.to_string_lossy().to_string()),
            scope: None,
            name: None,
            field: Some("tokens.access_token".to_string()),
            fallback_fields: Vec::new(),
            value: None,
        };
        let mut cache = HashMap::new();

        assert_eq!(
            resolve_secret_source(&source, "EXAMPLE_PROVIDER_EXPIRES_AT", &mut cache),
            Some("4102444800".to_string())
        );
    }
}
