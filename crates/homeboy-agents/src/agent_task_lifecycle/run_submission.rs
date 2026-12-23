use homeboy_control_plane_contract::MissionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a submission bound to its run. Sealed on the run record, set by the
/// submission that creates or replaces the run; only its control-plane binding
/// changes afterwards, through `AgentTaskAdvance::BindSubmission`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSubmission {
    /// Build of the controller that submitted the run.
    pub controller_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<CookRepositoryComponent>,
    /// The fanout portfolio that owns the run's mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fanout: Option<MissionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane: Option<ControlPlaneSubmission>,
}

/// The component a Cook's admission resolved its repository to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookRepositoryComponent {
    pub component_id: String,
    #[serde(default)]
    pub component_registered: bool,
}

impl CookRepositoryComponent {
    /// Read the component from an admission's repository identity.
    pub(crate) fn from_admission(identity: &Value) -> Option<Self> {
        Self::deserialize(identity).ok()
    }

    /// The component id, when admission found it registered.
    pub(crate) fn admitted_id(&self) -> Option<&str> {
        (self.component_registered && !self.component_id.is_empty())
            .then_some(self.component_id.as_str())
    }
}

/// The control-plane request a run is bound to. The record itself holds the
/// run, plan and task identities the request is checked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPlaneSubmission {
    pub idempotency_key: String,
    pub actor: String,
    pub accepted_at: String,
    pub plan_sha256: String,
    pub queue_only: bool,
}
