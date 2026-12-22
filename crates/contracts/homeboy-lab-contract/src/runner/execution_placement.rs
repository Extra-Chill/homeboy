//! Immutable execution-placement routing record.
//!
//! Routing owns this record. Providers consume it and append verified execution
//! outcomes; they never derive a replacement decision from process state.

use serde::{Deserialize, Serialize};

use super::Placement;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveExecutionPlacement {
    Local,
    Lab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPlacementRequirement {
    Local,
    Lab,
    Either,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerSelectionSource {
    Explicit,
    Policy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementRunnerSelection {
    pub runner_id: String,
    pub source: RunnerSelectionSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementFallback {
    pub local_allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementOverrideAuthorization {
    pub authorized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementIdentity {
    pub repository: String,
    pub workspace: String,
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

/// The canonical, immutable result of execution-placement policy resolution.
///
/// `decision_id` is a deterministic content identity. A changed routing input
/// deliberately produces a distinct decision and invalidates any persisted
/// routing result that referenced the old identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementDecision {
    pub decision_id: String,
    pub policy_id: String,
    pub policy_revision: String,
    pub identity: ExecutionPlacementIdentity,
    pub requested: Placement,
    pub required: ExecutionPlacementRequirement,
    pub selected: EffectiveExecutionPlacement,
    pub runner: Option<ExecutionPlacementRunnerSelection>,
    pub fallback: ExecutionPlacementFallback,
    pub override_authorization: ExecutionPlacementOverrideAuthorization,
}

/// Verified execution fact appended after the provider has run. It cannot
/// replace the routing decision and is intentionally authentication-free:
/// `RunnerJobExecutionContext` from #10943 supplies the authenticated attempt
/// binding when available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementOutcome {
    pub decision_id: String,
    pub effective: EffectiveExecutionPlacement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
}

/// Why a routed decision was replaced before staging, carried by the plan of
/// the replacement attempt and recorded on its run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementInvalidation {
    pub lifecycle_transition: String,
    pub prior_decision_id: String,
    pub replacement_decision_id: String,
    pub reasons: Vec<String>,
    pub evidence: ExecutionPlacementInvalidationEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementInvalidationEvidence {
    pub prior_identity: ExecutionPlacementIdentity,
    pub replacement_identity: ExecutionPlacementIdentity,
    pub prior_policy: ExecutionPlacementPolicyRef,
    pub replacement_policy: ExecutionPlacementPolicyRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlacementPolicyRef {
    pub id: String,
    pub revision: String,
}

/// Policy id of the decision a submission authors for itself when no router
/// supplied one.
///
/// It is authoritative about ownership — a run submitted and executed by this
/// controller really is controller-owned — but it is *derived*, not routed. A
/// real routing decision for the same run therefore supersedes it, and a
/// verifier that holds no routing decision treats it as absent rather than
/// contradicting it.
pub const CONTROLLER_LOCAL_SUBMISSION_POLICY_ID: &str = "controller-local-submission";

impl ExecutionPlacementDecision {
    /// Verifies the content identity and structural routing invariants before a
    /// persisted decision is trusted by another projection or execution path.
    pub fn is_valid(&self) -> bool {
        let expected_id = stable_id(
            &self.policy_id,
            &self.policy_revision,
            &self.identity,
            self.requested,
            self.required,
            self.selected,
            self.runner.as_ref(),
            &self.fallback,
            &self.override_authorization,
        );
        if self.decision_id != expected_id {
            return false;
        }
        match self.selected {
            EffectiveExecutionPlacement::Local => {
                self.runner.is_none() && self.permits_local_execution()
            }
            EffectiveExecutionPlacement::Lab => {
                self.required != ExecutionPlacementRequirement::Local
                    && self.requested != Placement::Local
                    && self
                        .runner
                        .as_ref()
                        .is_some_and(|runner| !runner.runner_id.trim().is_empty())
            }
        }
    }

    /// Whether this decision was derived by a submission in the absence of
    /// routing. See [`CONTROLLER_LOCAL_SUBMISSION_POLICY_ID`].
    pub fn is_submission_stamp(&self) -> bool {
        self.policy_id == CONTROLLER_LOCAL_SUBMISSION_POLICY_ID
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy_id: impl Into<String>,
        policy_revision: impl Into<String>,
        identity: ExecutionPlacementIdentity,
        requested: Placement,
        required: ExecutionPlacementRequirement,
        selected: EffectiveExecutionPlacement,
        runner: Option<ExecutionPlacementRunnerSelection>,
        fallback: ExecutionPlacementFallback,
        override_authorization: ExecutionPlacementOverrideAuthorization,
    ) -> Self {
        let policy_id = policy_id.into();
        let policy_revision = policy_revision.into();
        let decision_id = stable_id(
            &policy_id,
            &policy_revision,
            &identity,
            requested,
            required,
            selected,
            runner.as_ref(),
            &fallback,
            &override_authorization,
        );
        Self {
            decision_id,
            policy_id,
            policy_revision,
            identity,
            requested,
            required,
            selected,
            runner,
            fallback,
            override_authorization,
        }
    }

    /// The canonical decision for a run that executes on the controller.
    ///
    /// A controller-local run is still a *routed* run: it has an owner, and
    /// recovery, retry, and outcome verification all read that owner off this
    /// record. Leaving it null — which is what every purely local submission
    /// used to do — made an explicitly local run unrecoverable, because retry
    /// could not decode a decision that was never written (#11600).
    pub fn controller_local(
        policy_id: impl Into<String>,
        policy_revision: impl Into<String>,
        identity: ExecutionPlacementIdentity,
        requested: Placement,
    ) -> Self {
        let authorized = requested == Placement::Local;
        Self::new(
            policy_id,
            policy_revision,
            identity,
            requested,
            ExecutionPlacementRequirement::Either,
            EffectiveExecutionPlacement::Local,
            None,
            ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized,
                authority: authorized.then(|| "operator --placement local".to_string()),
            },
        )
    }

    pub fn permits_local_execution(&self) -> bool {
        self.selected == EffectiveExecutionPlacement::Local
            && self.required != ExecutionPlacementRequirement::Lab
            && (self.requested != Placement::Lab || self.override_authorization.authorized)
    }

    /// A policy-selected Lab attempt may fall back only when its immutable
    /// decision explicitly authorizes a verified local outcome. This is
    /// intentionally separate from a required Lab placement, even when both
    /// selected the same runner.
    pub fn permits_local_fallback(&self) -> bool {
        self.selected == EffectiveExecutionPlacement::Lab
            && self.fallback.local_allowed
            && self.required != ExecutionPlacementRequirement::Lab
    }

    pub fn verifies_outcome(&self, actual: EffectiveExecutionPlacement) -> bool {
        actual == self.selected
            || (actual == EffectiveExecutionPlacement::Local && self.permits_local_fallback())
    }

    pub fn outcome(
        &self,
        effective: EffectiveExecutionPlacement,
        runner_id: Option<String>,
    ) -> Option<ExecutionPlacementOutcome> {
        (self.is_valid()
            && self.verifies_outcome(effective)
            && match effective {
                EffectiveExecutionPlacement::Local => runner_id.is_none(),
                EffectiveExecutionPlacement::Lab => self
                    .runner
                    .as_ref()
                    .is_some_and(|runner| Some(runner.runner_id.as_str()) == runner_id.as_deref()),
            })
        .then(|| ExecutionPlacementOutcome {
            decision_id: self.decision_id.clone(),
            effective,
            runner_id,
        })
    }

    /// The evidence that `replacement` invalidates this decision, or `None`
    /// while the decision still holds.
    pub fn invalidated_by(&self, replacement: &Self) -> Option<ExecutionPlacementInvalidation> {
        let reasons = self.stale_reasons(replacement);
        let policy = |decision: &Self| ExecutionPlacementPolicyRef {
            id: decision.policy_id.clone(),
            revision: decision.policy_revision.clone(),
        };
        (!reasons.is_empty()).then(|| ExecutionPlacementInvalidation {
            lifecycle_transition: "pre_staging_replacement".to_string(),
            prior_decision_id: self.decision_id.clone(),
            replacement_decision_id: replacement.decision_id.clone(),
            reasons: reasons.into_iter().map(str::to_string).collect(),
            evidence: ExecutionPlacementInvalidationEvidence {
                prior_identity: self.identity.clone(),
                replacement_identity: replacement.identity.clone(),
                prior_policy: policy(self),
                replacement_policy: policy(replacement),
            },
        })
    }

    /// Names immutable routing inputs that make this decision stale relative to
    /// a replacement. Callers persist these reasons before entering the
    /// lifecycle transition that creates the replacement decision.
    pub fn stale_reasons(&self, replacement: &Self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if self.identity.repository != replacement.identity.repository {
            reasons.push("repository_changed");
        }
        if self.identity.workspace != replacement.identity.workspace {
            reasons.push("workspace_changed");
        }
        if self.identity.task != replacement.identity.task {
            reasons.push("task_changed");
        }
        if self.identity.candidate != replacement.identity.candidate {
            reasons.push("candidate_changed");
        }
        if self.identity.base != replacement.identity.base {
            reasons.push("base_changed");
        }
        if self.policy_id != replacement.policy_id {
            reasons.push("policy_changed");
        }
        if self.policy_revision != replacement.policy_revision {
            reasons.push("policy_revision_changed");
        }
        if self.requested != replacement.requested {
            reasons.push("requested_placement_changed");
        }
        if self.required != replacement.required {
            reasons.push("placement_requirement_changed");
        }
        if self.selected != replacement.selected {
            reasons.push("selected_placement_changed");
        }
        if self.runner != replacement.runner {
            reasons.push("runner_selection_changed");
        }
        if self.fallback != replacement.fallback {
            reasons.push("fallback_policy_changed");
        }
        if self.override_authorization != replacement.override_authorization {
            reasons.push("override_authorization_changed");
        }
        reasons
    }
}

#[allow(clippy::too_many_arguments)]
fn stable_id(
    policy_id: &str,
    policy_revision: &str,
    identity: &ExecutionPlacementIdentity,
    requested: Placement,
    required: ExecutionPlacementRequirement,
    selected: EffectiveExecutionPlacement,
    runner: Option<&ExecutionPlacementRunnerSelection>,
    fallback: &ExecutionPlacementFallback,
    override_authorization: &ExecutionPlacementOverrideAuthorization,
) -> String {
    // FNV-1a is sufficient here: this is a stable evidence identity, not an
    // authorization token. #10943 supplies authenticated job context separately.
    let value = format!(
        "{policy_id}\0{policy_revision}\0{}\0{}\0{}\0{:?}\0{:?}\0{:?}\0{}\0{}\0{:?}\0{:?}\0{}\0{:?}\0{}\0{:?}",
        identity.repository,
        identity.workspace,
        identity.task,
        requested,
        required,
        selected,
        identity.candidate.as_deref().unwrap_or_default(),
        identity.base.as_deref().unwrap_or_default(),
        runner.map(|runner| &runner.runner_id),
        runner.map(|runner| runner.source),
        fallback.local_allowed,
        fallback.reason,
        override_authorization.authorized,
        override_authorization.authority,
    );
    let hash = value.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!("epd-{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(candidate: Option<&str>, revision: &str) -> ExecutionPlacementDecision {
        ExecutionPlacementDecision::new(
            "lab-route",
            revision,
            ExecutionPlacementIdentity {
                repository: "repo".to_string(),
                workspace: "workspace".to_string(),
                task: "test".to_string(),
                candidate: candidate.map(str::to_string),
                base: Some("base".to_string()),
            },
            Placement::Lab,
            ExecutionPlacementRequirement::Lab,
            EffectiveExecutionPlacement::Lab,
            Some(ExecutionPlacementRunnerSelection {
                runner_id: "lab-a".to_string(),
                source: RunnerSelectionSource::Explicit,
            }),
            ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        )
    }

    #[test]
    fn validation_rejects_a_forged_content_identity() {
        let mut decision = decision(None, "1");
        assert!(decision.is_valid());

        decision.decision_id = "forged".to_string();
        assert!(!decision.is_valid());
    }

    #[test]
    fn validation_rejects_impossible_local_and_lab_decisions() {
        let local = ExecutionPlacementDecision::new(
            "lab-route",
            "1",
            ExecutionPlacementIdentity {
                repository: "repo".to_string(),
                workspace: "workspace".to_string(),
                task: "test".to_string(),
                candidate: None,
                base: None,
            },
            Placement::Lab,
            ExecutionPlacementRequirement::Lab,
            EffectiveExecutionPlacement::Local,
            None,
            ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        );
        assert!(!local.is_valid());

        let mut lab = decision(None, "1");
        lab.runner = None;
        let lab = rebuild(lab);
        assert!(!lab.is_valid());
    }

    fn rebuild(decision: ExecutionPlacementDecision) -> ExecutionPlacementDecision {
        ExecutionPlacementDecision::new(
            decision.policy_id,
            decision.policy_revision,
            decision.identity,
            decision.requested,
            decision.required,
            decision.selected,
            decision.runner,
            decision.fallback,
            decision.override_authorization,
        )
    }

    #[test]
    fn local_fallback_requires_explicit_authorization_outside_required_lab() {
        let required = decision(None, "1");
        assert!(!required.verifies_outcome(EffectiveExecutionPlacement::Local));
        assert!(!required.permits_local_fallback());

        let mut policy_selected = decision(None, "1");
        policy_selected.requested = Placement::LabOrLocal;
        policy_selected.required = ExecutionPlacementRequirement::Either;
        policy_selected.fallback.local_allowed = true;
        assert!(policy_selected.permits_local_fallback());
        assert!(policy_selected.verifies_outcome(EffectiveExecutionPlacement::Local));
    }

    /// Every changed routing input is named as a stale reason and produces a
    /// distinct content identity, so persisted results for the old decision
    /// are invalidated.
    #[test]
    fn changed_routing_inputs_are_named_and_invalidate_the_decision() {
        let original = decision(Some("a"), "1");
        assert!(original.stale_reasons(&decision(Some("a"), "1")).is_empty());

        let mut workspace_and_task = original.clone();
        workspace_and_task.identity.workspace = "other-workspace".to_string();
        workspace_and_task.identity.task = "other-task".to_string();
        let mut runner_source = original.clone();
        runner_source
            .runner
            .as_mut()
            .expect("Lab runner selection")
            .source = RunnerSelectionSource::Policy;

        for (replacement, expected) in [
            (
                decision(Some("b"), "2"),
                vec!["candidate_changed", "policy_revision_changed"],
            ),
            (
                rebuild(workspace_and_task),
                vec!["workspace_changed", "task_changed"],
            ),
            (rebuild(runner_source), vec!["runner_selection_changed"]),
        ] {
            assert_eq!(original.stale_reasons(&replacement), expected);
            assert_ne!(
                original.decision_id, replacement.decision_id,
                "{expected:?}"
            );
        }
    }
}
