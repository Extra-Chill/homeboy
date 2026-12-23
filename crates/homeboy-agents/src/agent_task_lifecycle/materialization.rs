//! What the controller recorded about placing a run's source and services on a
//! Lab runner.

use homeboy_core::repository_integrity::RepositoryIntegrityEvidence;
use homeboy_core::source_snapshot::SourceSnapshot;
use serde::{Deserialize, Serialize};

pub const LAB_SOURCE_CHECKOUT_SCHEMA: &str = "homeboy/lab-source-checkout/v1";

/// The source a run was materialized from and the runner that supervises its
/// services. Sealed on the run record and changed only through a typed
/// transition. Once a run has it, it stays, empty or not, so a cleared value
/// cannot be taken for one an older process dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Materialization {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_checkout: Option<SourceCheckout>,
    /// Set when the plan declares services, which then run on the runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_supervisor: Option<ServiceSupervisor>,
}

/// The controller checkout: observed before it is synced to the runner, and
/// the synced snapshot of it afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourceCheckout {
    Synced(Box<SourceSnapshot>),
    Observed(LabSourceCheckout),
}

/// The Git state of the controller checkout. Facts Git could not report are
/// null. The Lab circuit breaker hashes this, so every field is serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabSourceCheckout {
    pub schema: String,
    pub local_path: String,
    pub git_branch: Option<String>,
    pub git_sha: Option<String>,
    pub git_remote: Option<String>,
    pub dirty: Option<bool>,
}

impl SourceCheckout {
    pub fn local_path(&self) -> Option<&str> {
        match self {
            Self::Synced(snapshot) => snapshot.local_path.as_deref(),
            Self::Observed(checkout) => Some(&checkout.local_path),
        }
    }

    pub(crate) fn repository_integrity_evidence(&self) -> Option<&RepositoryIntegrityEvidence> {
        match self {
            Self::Synced(snapshot) => snapshot.repository_integrity_evidence.as_ref(),
            Self::Observed(_) => None,
        }
    }

    /// A checkout known only by its path.
    #[cfg(any(test, feature = "test-support"))]
    pub fn at_path_for_test(path: impl Into<String>) -> Self {
        Self::Observed(LabSourceCheckout {
            schema: LAB_SOURCE_CHECKOUT_SCHEMA.to_string(),
            local_path: path.into(),
            git_branch: None,
            git_sha: None,
            git_remote: None,
            dirty: None,
        })
    }
}

/// The runner that owns the run's managed services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSupervisor {
    pub runner_id: String,
    pub remote_workspace: String,
}

impl ServiceSupervisor {
    pub(crate) fn state_ref(&self, run_id: &str) -> String {
        format!(
            "homeboy://runner/{}/agent-task-runs/{run_id}/service-supervisor/state",
            self.runner_id
        )
    }
}
