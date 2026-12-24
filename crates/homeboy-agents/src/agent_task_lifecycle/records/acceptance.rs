//! The verdict an independent reviewer gave the exact promoted candidate.

use serde::{Deserialize, Serialize};

use super::AgentTaskAcceptanceRequirement;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskAcceptanceVerdict {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAcceptanceRecord {
    pub requirement: AgentTaskAcceptanceRequirement,
    pub verdict: AgentTaskAcceptanceVerdict,
    /// Exact promoted content accepted by the authority. A commit SHA alone is
    /// insufficient because a dirty worktree can change without moving HEAD.
    pub candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    pub base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<
        crate::agent_task_lifecycle::acceptance_verifier::AgentTaskAcceptanceVerifierProvenance,
    >,
    /// The complete signed authority response. This is the canonical durable
    /// attestation used to revalidate acceptance after a controller restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation:
        Option<crate::agent_task_lifecycle::acceptance_verifier::AgentTaskAcceptanceAttestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<AgentTaskAcceptanceHistory>,
    /// A rejection permits exactly one explicit repair continuation for this
    /// candidate. A changed candidate invalidates the verdict and resets it.
    #[serde(default)]
    pub repair_attempts: u8,
    /// What the reviewer asked the repair to address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_feedback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAcceptanceHistory {
    pub verdict: AgentTaskAcceptanceVerdict,
    pub candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    pub base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<
        crate::agent_task_lifecycle::acceptance_verifier::AgentTaskAcceptanceVerifierProvenance,
    >,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation:
        Option<crate::agent_task_lifecycle::acceptance_verifier::AgentTaskAcceptanceAttestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
}

impl AgentTaskAcceptanceRecord {
    pub(crate) fn pending(
        requirement: AgentTaskAcceptanceRequirement,
        candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
        base_sha: String,
    ) -> Self {
        Self {
            requirement,
            verdict: AgentTaskAcceptanceVerdict::Pending,
            candidate,
            base_sha,
            actor: None,
            recorded_at: None,
            provider_ref: None,
            verifier: None,
            attestation: None,
            signature: None,
            key_id: None,
            evidence_refs: Vec::new(),
            history: Vec::new(),
            repair_attempts: 0,
            repair_feedback: None,
        }
    }

    /// The feedback a repair of this rejected candidate must address.
    pub(crate) fn rejection_feedback(&self) -> Option<&str> {
        self.repair_feedback.as_deref().filter(|feedback| {
            self.verdict == AgentTaskAcceptanceVerdict::Rejected && !feedback.is_empty()
        })
    }

    pub(crate) fn matches_candidate(
        &self,
        candidate: &crate::agent_task_promotion::AgentTaskCandidateFingerprint,
        base_sha: &str,
    ) -> bool {
        &self.candidate == candidate && self.base_sha == base_sha
    }

    pub(crate) fn archive(&mut self) {
        if self.verdict != AgentTaskAcceptanceVerdict::Pending {
            self.history.push(AgentTaskAcceptanceHistory {
                verdict: self.verdict,
                candidate: self.candidate.clone(),
                base_sha: self.base_sha.clone(),
                actor: self.actor.clone(),
                recorded_at: self.recorded_at.clone(),
                provider_ref: self.provider_ref.clone(),
                verifier: self.verifier.clone(),
                attestation: self.attestation.clone(),
                signature: self.signature.clone(),
                key_id: self.key_id.clone(),
                evidence_refs: self.evidence_refs.clone(),
            });
        }
    }
}
