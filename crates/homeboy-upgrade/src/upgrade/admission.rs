//! Controller-upgrade admission hook.

use homeboy_core::error::Result;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ControllerUpgradeAdmission {
    pub schema: &'static str,
    pub active: usize,
    pub stale: usize,
    pub suspect: usize,
    pub unreconciled: usize,
    pub reconcilable: usize,
    pub record_health: serde_json::Value,
    pub blockers: Vec<ControllerUpgradeBlocker>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ControllerUpgradeBlocker {
    pub run_id: String,
    /// State plane that exclusively owns remediation for this blocker.
    pub owner: String,
    /// Bounded state affected by the owning reconciler.
    pub scope: String,
    /// State the owning action establishes when it succeeds.
    pub postcondition: String,
    pub liveness: &'static str,
    pub reason: String,
    /// The single executable action selected for this blocker.
    pub action: String,
}

impl ControllerUpgradeAdmission {
    pub fn allows_controller_replacement(&self) -> bool {
        self.blockers.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SchemaChangeWork {
    pub id: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_run_id: Option<String>,
    pub inspect_command: String,
}

/// Supplies agent-task liveness evidence before the controller binary changes.
pub trait ControllerUpgradeAdmissionProvider: Send + Sync {
    fn controller_upgrade_admission(&self) -> Result<ControllerUpgradeAdmission>;

    /// Schema switches must preserve all non-terminal work, not just live owners.
    fn non_terminal_work(&self, _draining: bool) -> Result<Vec<SchemaChangeWork>> {
        Ok(Vec::new())
    }
}

struct NoopControllerUpgradeAdmissionProvider;

impl ControllerUpgradeAdmissionProvider for NoopControllerUpgradeAdmissionProvider {
    fn controller_upgrade_admission(&self) -> Result<ControllerUpgradeAdmission> {
        Ok(ControllerUpgradeAdmission {
            schema: "homeboy/controller-upgrade-admission/v1",
            active: 0,
            stale: 0,
            suspect: 0,
            unreconciled: 0,
            reconcilable: 0,
            record_health: serde_json::Value::Null,
            blockers: Vec::new(),
        })
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn ControllerUpgradeAdmissionProvider,
    noop: NoopControllerUpgradeAdmissionProvider,
    register: pub fn register_controller_upgrade_admission_provider,
    with: pub(crate) fn with_controller_upgrade_admission,
}

/// Read controller-upgrade admission from the registered provider.
pub fn controller_upgrade_admission() -> Result<ControllerUpgradeAdmission> {
    with_controller_upgrade_admission(|provider| provider.controller_upgrade_admission())
}
