//! The one admission verdict for a capacity or pressure condition (#20354).
//!
//! Every site that meets a busy or pressured runner asks this owner whether
//! to wait or refuse: Cook preview, the detached Cook handoff, Lab dispatch
//! preparation, a dispatch-time refusal, recovery, and the Lab gate. Capacity
//! (`capacity_reached`, a `capacity_blocked` readiness) and transient pressure
//! are always [`AdmissionVerdict::Wait`]. Only a reason that waiting cannot
//! clear — a policy or capability refusal, a disconnected or stale runner —
//! is [`AdmissionVerdict::Refuse`], and the reason names the runner condition.
use crate::parsed_command_preflight::{LabReadinessSnapshot, READINESS_UNOBSERVED};
use crate::substrate_wait::TRANSIENT_ADMISSION_REASONS;

/// Whether work that met a runner condition is admitted, waits, or fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionVerdict {
    /// Nothing blocks admission.
    Admit,
    /// The runner is busy, pressured, or not observed yet. Re-observing
    /// clears it without anyone acting on the runner, so the work keeps its
    /// place in the admission queue.
    Wait { reason: String },
    /// A reason that waiting cannot clear.
    Refuse { reason: String },
}

impl AdmissionVerdict {
    /// The verdict for a runner's refusal reasons (`RunnerAvailability` or
    /// readiness reasons). No reason admits; any reason waiting cannot clear
    /// refuses and is named; otherwise the work waits.
    pub fn for_reasons<'a>(reasons: impl IntoIterator<Item = &'a str>) -> Self {
        let reasons: Vec<&str> = reasons.into_iter().collect();
        if reasons.is_empty() {
            return Self::Admit;
        }
        let hard: Vec<&str> = reasons
            .iter()
            .copied()
            .filter(|reason| !TRANSIENT_ADMISSION_REASONS.contains(reason))
            .collect();
        if hard.is_empty() {
            Self::Wait {
                reason: reasons.join(", "),
            }
        } else {
            Self::Refuse {
                reason: hard.join(", "),
            }
        }
    }

    /// The verdict for a Lab readiness snapshot. A connected but busy
    /// (`capacity_blocked`), momentarily ineligible, or unobserved Lab flaps
    /// with load and waits; a Lab that lacks a required capability, or is
    /// absent, disconnected, or stale, refuses.
    pub fn for_lab_readiness(readiness: &LabReadinessSnapshot) -> Self {
        let reason = if readiness.reasons.is_empty() {
            readiness.state.clone()
        } else {
            format!("{}: {}", readiness.state, readiness.reasons.join("; "))
        };
        match readiness.state.as_str() {
            "connected_ready" => Self::Admit,
            "capacity_blocked" | "connected_ineligible" | READINESS_UNOBSERVED
                if !readiness
                    .reasons
                    .iter()
                    .any(|reason| reason == "required_capabilities_unavailable") =>
            {
                Self::Wait { reason }
            }
            _ => Self::Refuse { reason },
        }
    }

    /// The verdict for a recorded runner refusal, read from its structured
    /// details only (never prose): `runner_availability.reasons`,
    /// `readiness_reasons`, and the `admission_reason` a pressure or
    /// capacity refusal states. A refusal that names no runner reason is not
    /// a capacity condition and refuses.
    pub fn for_refusal(details: &serde_json::Value) -> Self {
        let reasons: Vec<&str> = [
            &details["runner_availability"]["reasons"],
            &details["readiness_reasons"],
        ]
        .into_iter()
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .chain(details["admission_reason"].as_str())
        .collect();
        match Self::for_reasons(reasons) {
            Self::Admit => Self::Refuse {
                reason: "no runner admission reason recorded".to_string(),
            },
            verdict => verdict,
        }
    }

    pub fn is_wait(&self) -> bool {
        matches!(self, Self::Wait { .. })
    }

    /// The named reason of a `Wait` or `Refuse` verdict.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Admit => None,
            Self::Wait { reason } | Self::Refuse { reason } => Some(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readiness(state: &str, reasons: &[&str]) -> LabReadinessSnapshot {
        LabReadinessSnapshot {
            state: state.into(),
            selected_runner_id: Some("lab".into()),
            available_runner_ids: Vec::new(),
            reasons: reasons.iter().map(|reason| reason.to_string()).collect(),
            remediation_commands: Vec::new(),
            repair_admitted_runner_ids: Vec::new(),
        }
    }

    #[test]
    fn capacity_and_pressure_always_wait_and_only_hard_reasons_refuse() {
        for reasons in [
            &["capacity_reached"][..],
            &["pressure"],
            &["capacity_reached", "pressure"],
        ] {
            assert!(AdmissionVerdict::for_reasons(reasons.iter().copied()).is_wait());
            assert!(
                AdmissionVerdict::for_lab_readiness(&readiness("capacity_blocked", reasons))
                    .is_wait()
            );
            assert!(AdmissionVerdict::for_refusal(
                &serde_json::json!({"runner_availability": {"reasons": reasons}})
            )
            .is_wait());
        }
        assert!(AdmissionVerdict::for_refusal(
            &serde_json::json!({"admission_reason": "pressure"})
        )
        .is_wait());
        assert_eq!(
            AdmissionVerdict::for_reasons(["pressure", "not_connected"]),
            AdmissionVerdict::Refuse {
                reason: "not_connected".into()
            }
        );
        assert!(matches!(
            AdmissionVerdict::for_lab_readiness(&readiness(
                "capacity_blocked",
                &["required_capabilities_unavailable"]
            )),
            AdmissionVerdict::Refuse { .. }
        ));
        assert!(matches!(
            AdmissionVerdict::for_lab_readiness(&readiness("disconnected", &[])),
            AdmissionVerdict::Refuse { .. }
        ));
        assert!(!AdmissionVerdict::for_refusal(&serde_json::json!({})).is_wait());
        assert_eq!(
            AdmissionVerdict::for_reasons(std::iter::empty()),
            AdmissionVerdict::Admit
        );
    }
}
