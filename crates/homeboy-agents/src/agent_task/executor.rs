use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskExecutor {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_selection: Option<AgentTaskRuntimeSelection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskRuntimeSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub substrate_ref: Option<String>,
}

impl AgentTaskExecutor {
    /// Remap the explicitly supported provider workspace configuration fields.
    ///
    /// Providers receive the task workspace as the authoritative root. Providers
    /// that retain a workspace root in their config must use one of these
    /// declared shapes rather than relying on ambient config key matching.
    pub fn remap_workspace_root(&mut self, root: &str) {
        let Some(config) = self.config.as_object_mut() else {
            return;
        };

        if let Some(workspace) = config.get_mut("workspace").and_then(Value::as_object_mut) {
            if workspace.contains_key("root") {
                workspace.insert("root".to_string(), Value::String(root.to_string()));
            }
        }
        if config.contains_key("workspace_root") {
            config.insert(
                "workspace_root".to_string(),
                Value::String(root.to_string()),
            );
        }
    }

    /// Set the scheduler-owned temporary directory through the declared runtime
    /// environment contract without inferring environment names from config.
    pub fn set_runtime_tmpdir(&mut self, path: &str) {
        if !self.config.is_object() {
            self.config = Value::Object(Default::default());
        }
        let config = self.config.as_object_mut().expect("executor config object");
        if !config.get("runtime_env").is_some_and(Value::is_object) {
            config.insert("runtime_env".to_string(), Value::Object(Default::default()));
        }
        config
            .get_mut("runtime_env")
            .and_then(Value::as_object_mut)
            .expect("runtime environment object")
            .insert("TMPDIR".to_string(), Value::String(path.to_string()));
    }

    pub fn runtime_selection(&self) -> AgentTaskRuntimeSelection {
        let explicit = self.runtime_selection.clone().unwrap_or_default();
        AgentTaskRuntimeSelection {
            runtime_id: explicit.runtime_id,
            executor_backend: explicit
                .executor_backend
                .or_else(|| Some(self.backend.clone())),
            executor_provider_id: explicit
                .executor_provider_id
                .or_else(|| self.selector.clone()),
            ai_provider_id: explicit
                .ai_provider_id
                .or_else(|| config_string(&self.config, "provider")),
            model: explicit.model.or_else(|| self.model.clone()),
            substrate_ref: explicit.substrate_ref,
        }
    }

    pub fn runtime_id(&self) -> Option<&str> {
        self.runtime_selection
            .as_ref()
            .and_then(|selection| selection.runtime_id.as_deref())
    }

    pub fn executor_backend(&self) -> &str {
        self.runtime_selection
            .as_ref()
            .and_then(|selection| selection.executor_backend.as_deref())
            .unwrap_or(&self.backend)
    }

    pub fn provider(&self) -> Option<&str> {
        self.runtime_selection
            .as_ref()
            .and_then(|selection| selection.ai_provider_id.as_deref())
            .or_else(|| config_str(&self.config, "provider"))
    }

    pub fn model(&self) -> Option<&str> {
        self.runtime_selection
            .as_ref()
            .and_then(|selection| selection.model.as_deref())
            .or(self.model.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unrecognized_runtime_routing_is_rejected_instead_of_selecting_defaults() {
        let base = json!({
            "backend": "default-backend",
            "selector": "default-provider",
            "config": { "provider": "default-ai-provider" }
        });
        let mut outer = base.clone();
        outer["runtime"] = json!({ "runtime_id": "requested-runtime" });
        assert!(serde_json::from_value::<AgentTaskExecutor>(outer).is_err());
        for field in ["backend", "selector", "provider", "executor_provider"] {
            let mut input = base.clone();
            input["runtime_selection"] = json!({ (field): "requested-route" });
            assert!(
                serde_json::from_value::<AgentTaskExecutor>(input).is_err(),
                "{field} must not become default routing"
            );
        }
    }

    #[test]
    fn remaps_only_declared_provider_workspace_fields() {
        let mut executor = AgentTaskExecutor {
            backend: "test".to_string(),
            selector: None,
            runtime_selection: None,
            required_capabilities: Vec::new(),
            secret_env: Vec::new(),
            model: None,
            config: json!({
                "workspace": { "root": "/original", "label": "keep" },
                "workspace_root": "/original",
                "unrelated_root": "/original"
            }),
        };

        executor.remap_workspace_root("/candidate");

        assert_eq!(executor.config["workspace"]["root"], "/candidate");
        assert_eq!(executor.config["workspace_root"], "/candidate");
        assert!(executor.config.get("workspace_permission_root").is_none());
        assert_eq!(executor.config["unrelated_root"], "/original");
    }

    #[test]
    fn sets_only_tmpdir_in_declared_runtime_environment() {
        let mut executor = AgentTaskExecutor {
            backend: "test".to_string(),
            selector: None,
            runtime_selection: None,
            required_capabilities: Vec::new(),
            secret_env: Vec::new(),
            model: None,
            config: json!({
                "runtime_env": { "KEEP": "value", "TMPDIR": "/old" },
                "unrelated_tmpdir": "/unchanged"
            }),
        };

        executor.set_runtime_tmpdir("/allocated");

        assert_eq!(executor.config["runtime_env"]["TMPDIR"], "/allocated");
        assert_eq!(executor.config["runtime_env"]["KEEP"], "value");
        assert_eq!(executor.config["unrelated_tmpdir"], "/unchanged");
    }
}

fn config_str<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config.get(key).and_then(Value::as_str)
}

fn config_string(config: &Value, key: &str) -> Option<String> {
    config_str(config, key).map(str::to_string)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskSourceRef {
    pub kind: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskWorkspace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub mode: AgentTaskWorkspaceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<String>,
    /// Ownership and provenance for one concrete provider execution. This is
    /// intentionally path-free so the same contract survives Lab remapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AgentTaskAttemptWorkspace>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub materialization: Value,
    /// Author and message of the candidate commit harvest writes, resolved on
    /// the controller in the destination checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_commit: Option<super::AgentTaskCandidateCommit>,
    /// The remote-tracking ref of the branch the task publishes to, resolved
    /// on the controller. Commits already there (an existing pull request's)
    /// are the task's own, so harvest never counts them as upstream (#20678).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_remote_ref: Option<String>,
}

impl Default for AgentTaskWorkspace {
    fn default() -> Self {
        Self {
            kind: None,
            mode: AgentTaskWorkspaceMode::Ephemeral,
            root: None,
            slug: None,
            component_id: None,
            branch: None,
            base_ref: None,
            task_url: None,
            cleanup: None,
            attempt: None,
            materialization: Value::Null,
            candidate_commit: None,
            own_remote_ref: None,
        }
    }
}

/// Immutable ownership information for one provider attempt workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAttemptWorkspace {
    pub identity: String,
    pub base_ref: String,
    pub base_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<AgentTaskCandidateAdoption>,
}

/// An explicit decision to continue a previously harvested candidate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCandidateAdoption {
    pub source_attempt: String,
    pub candidate: super::AgentTaskCandidate,
    pub provider_backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_model: Option<String>,
    pub decision: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AgentTaskWorkspaceMode {
    #[default]
    Ephemeral,
    Existing,
    Materialized,
}
