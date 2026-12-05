//! Host-owned placement policy: may workloads run on this machine at all?
//!
//! One key, `/placement/local`, answers it: `allowed` (default) or `denied`.
//! Two layers resolve it. A root-owned host policy file
//! (`/etc/homeboy/policy.json`) wins over the user config file
//! (`homeboy.json`), and `homeboy config set` refuses to write a key the host
//! policy owns. [`resolve`] is the only reader; every placement consumer asks
//! it, so status, `config show`, preflight, offload, and Cook admission cannot
//! disagree.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Config pointer that owns the local placement policy.
pub const PLACEMENT_LOCAL_POINTER: &str = "/placement/local";

/// Root-owned host policy file. Keys present here take precedence over the
/// user config and cannot be changed with `homeboy config set`.
pub const HOST_POLICY_PATH: &str = "/etc/homeboy/policy.json";

/// Additional host policy layer used by the test harness to exercise the host
/// layer without root. It never replaces [`HOST_POLICY_PATH`]: a key present in
/// the real host policy always wins, so this variable cannot relax it.
pub const HOST_POLICY_PATH_ENV: &str = "HOMEBOY_HOST_POLICY_PATH";

/// Whether workloads may execute on this host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPlacement {
    #[default]
    Allowed,
    Denied,
}

impl LocalPlacement {
    pub fn is_denied(self) -> bool {
        matches!(self, Self::Denied)
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// The `/placement` section of the user config file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementConfig {
    #[serde(default)]
    pub local: LocalPlacement,
}

/// Where the effective placement policy came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlacementPolicySource {
    /// No layer sets the key; the built-in default applies.
    Builtin,
    /// The user config file sets the key.
    UserConfig { path: String },
    /// A host policy file sets the key; `config set` cannot change it.
    HostPolicy { path: String },
}

impl std::fmt::Display for PlacementPolicySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin => write!(f, "built-in default"),
            Self::UserConfig { path } => write!(f, "user config {path}"),
            Self::HostPolicy { path } => write!(f, "host policy {path}"),
        }
    }
}

/// The resolved placement policy and its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectivePlacementPolicy {
    pub pointer: &'static str,
    pub local: LocalPlacement,
    pub source: PlacementPolicySource,
}

impl EffectivePlacementPolicy {
    pub fn denies_local(&self) -> bool {
        self.local.is_denied()
    }

    /// `"/placement/local" (host policy /etc/homeboy/policy.json)`, the label
    /// every refusal names.
    pub fn label(&self) -> String {
        format!("`{}` ({})", self.pointer, self.source)
    }
}

/// Host policy layers in precedence order: the real host file first, then the
/// test-harness layer.
fn host_policy_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(HOST_POLICY_PATH)];
    if let Some(path) = std::env::var_os(HOST_POLICY_PATH_ENV).filter(|path| !path.is_empty()) {
        paths.push(PathBuf::from(path));
    }
    paths
}

/// Read one host policy layer. A missing file is no layer; a file that exists
/// but cannot be read or parsed fails closed as a policy that manages
/// everything and denies local placement.
fn read_host_policy(path: &Path) -> Option<Value> {
    match std::fs::read_to_string(path) {
        Ok(content) => Some(serde_json::from_str(&content).unwrap_or_else(|_| unreadable_policy())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(unreadable_policy()),
    }
}

fn unreadable_policy() -> Value {
    serde_json::json!({ "placement": { "local": "denied" } })
}

/// The host policy file that manages `pointer`, if any. A pointer is managed
/// when the host policy sets it, one of its parents, or one of its children.
pub fn host_managing_path(pointer: &str) -> Option<PathBuf> {
    host_policy_paths()
        .into_iter()
        .find(|path| read_host_policy(path).is_some_and(|policy| manages_pointer(&policy, pointer)))
}

fn manages_pointer(policy: &Value, pointer: &str) -> bool {
    let mut leaves = Vec::new();
    collect_leaf_pointers(policy, String::new(), &mut leaves);
    leaves.iter().any(|leaf| {
        leaf == pointer
            || pointer.is_empty()
            || leaf.starts_with(&format!("{pointer}/"))
            || pointer.starts_with(&format!("{leaf}/"))
    })
}

fn collect_leaf_pointers(value: &Value, prefix: String, leaves: &mut Vec<String>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                let token = key.replace('~', "~0").replace('/', "~1");
                collect_leaf_pointers(child, format!("{prefix}/{token}"), leaves);
            }
        }
        _ if !prefix.is_empty() => leaves.push(prefix),
        _ => {}
    }
}

fn parse_local(value: &Value) -> LocalPlacement {
    // An unrecognized host value fails closed.
    serde_json::from_value(value.clone()).unwrap_or(LocalPlacement::Denied)
}

/// Resolve the effective placement policy: host policy, then user config,
/// then the built-in default.
pub fn resolve() -> EffectivePlacementPolicy {
    for path in host_policy_paths() {
        if let Some(value) = read_host_policy(&path)
            .as_ref()
            .and_then(|policy| policy.pointer(PLACEMENT_LOCAL_POINTER))
        {
            return EffectivePlacementPolicy {
                pointer: PLACEMENT_LOCAL_POINTER,
                local: parse_local(value),
                source: PlacementPolicySource::HostPolicy {
                    path: path.display().to_string(),
                },
            };
        }
    }
    if crate::defaults::config_file_value(PLACEMENT_LOCAL_POINTER).is_some() {
        return EffectivePlacementPolicy {
            pointer: PLACEMENT_LOCAL_POINTER,
            local: crate::defaults::load_config().placement.local,
            source: PlacementPolicySource::UserConfig {
                path: crate::defaults::config_path().unwrap_or_default(),
            },
        };
    }
    EffectivePlacementPolicy {
        pointer: PLACEMENT_LOCAL_POINTER,
        local: LocalPlacement::Allowed,
        source: PlacementPolicySource::Builtin,
    }
}

/// The policy when it denies local placement on this host.
pub fn local_denial() -> Option<EffectivePlacementPolicy> {
    Some(resolve()).filter(EffectivePlacementPolicy::denies_local)
}

/// Refuse `homeboy config set`/`remove` on a key the host policy owns.
pub fn ensure_not_host_managed(pointer: &str) -> crate::Result<()> {
    match host_managing_path(pointer) {
        Some(path) => Err(crate::Error::new(
            crate::ErrorCode::ConfigInvalidValue,
            format!("`{pointer}` is managed by {}", path.display()),
            serde_json::json!({
                "key": pointer,
                "managed_by": path.display().to_string(),
                "problem": "host-managed key",
            }),
        )
        .with_hint(format!(
            "Edit {} as its owner (root) to change this value.",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// The refusal for local workload execution under a denying policy, before
/// anything is spawned. It names the policy source and the runner repair
/// commands; it never offers a flag, because no flag overrides this policy.
pub fn local_denied_by_host_error(
    policy: &EffectivePlacementPolicy,
    what: &str,
    runner: Option<&str>,
    reason: Option<&str>,
) -> crate::Error {
    let target = runner.unwrap_or("<runner>");
    let doctor = format!("homeboy runner doctor {target} --repair");
    let connect = format!("homeboy runner connect {target}");
    let reason_text = reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    crate::Error::new(
        crate::ErrorCode::PlacementLocalDeniedByHost,
        format!(
            "{what}: local execution is denied by {}{reason_text}. Workloads on this host run only on a Lab runner. Run `{doctor}` or `{connect}` and retry.",
            policy.label()
        ),
        serde_json::json!({
            "field": policy.pointer,
            "policy": policy,
            "runner_id": runner,
            "reason": reason,
            "remediation_commands": [doctor, connect],
            "run_created": false,
        }),
    )
}

/// The placement record every observed run carries:
/// `{requested, resolved, policy_source}`.
pub fn observed_placement() -> Option<Value> {
    let result = crate::parsed_command_preflight::captured_result()?;
    let requested = match result.placement.requested {
        homeboy_lab_contract::Placement::Auto => "auto",
        homeboy_lab_contract::Placement::Local => "local",
        homeboy_lab_contract::Placement::Lab => "lab",
        homeboy_lab_contract::Placement::LabOrLocal => "lab-or-local",
    };
    let resolved = match result.placement.selected {
        homeboy_lab_contract::EffectiveExecutionPlacement::Lab => "lab",
        homeboy_lab_contract::EffectiveExecutionPlacement::Local => "local",
    };
    let policy = resolve();
    Some(serde_json::json!({
        "requested": requested,
        "resolved": resolved,
        "policy": policy.local,
        "policy_source": policy.source,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manages_pointer_matches_key_parents_and_children() {
        let policy = serde_json::json!({ "placement": { "local": "denied" } });
        assert!(manages_pointer(&policy, "/placement/local"));
        assert!(manages_pointer(&policy, "/placement"));
        assert!(manages_pointer(&policy, ""));
        assert!(manages_pointer(&policy, "/placement/local/x"));
        assert!(!manages_pointer(&policy, "/placement_other"));
        assert!(!manages_pointer(&policy, "/lab/preferred_runner"));
    }
}
