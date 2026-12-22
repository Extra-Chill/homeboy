use serde_json::Value;

/// Workspace evidence on a plan task or provider request, not lifecycle state.
/// These names are part of the scheduler and Lab transport contract.
#[derive(Clone, Copy)]
pub enum WorkspaceEvidence {
    Identity,
    Predecessor,
    AttemptIdentity,
    BaseSnapshot,
    Continuation,
    LogicalBranch,
}

impl WorkspaceEvidence {
    fn key(self) -> &'static str {
        match self {
            Self::Identity => "cook_workspace_identity",
            Self::Predecessor => "cook_workspace_identity_predecessor",
            Self::AttemptIdentity => "cook_attempt_workspace_identity",
            Self::BaseSnapshot => "cook_workspace_base_snapshot",
            Self::Continuation => "cook_continuation_workspace",
            Self::LogicalBranch => "logical_workspace_branch",
        }
    }

    pub fn get(self, request: &Value) -> Option<&Value> {
        request.get(self.key())
    }

    pub fn set(self, request: &mut Value, value: Value) {
        request[self.key()] = value;
    }

    pub fn remove(self, request: &mut serde_json::Map<String, Value>) {
        request.remove(self.key());
    }
}
