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
use crate::{Error, ErrorCode};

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
            "stale"
                if readiness.reasons.iter().any(|reason| {
                    crate::substrate_wait::controller_behind_wait(reason).is_some()
                }) =>
            {
                Self::Wait { reason }
            }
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

    /// The verdict for a refusal, read from its error code and structured
    /// details only (never prose). Its runner reasons —
    /// `runner_availability.reasons`, `readiness_reasons`, and the
    /// `admission_reason` a pressure, capacity, or reservation hold states —
    /// decide first. A substrate condition that clears on re-observation
    /// (a contended runtime promotion, an ineligible runner, unobserved
    /// readiness, an admission timeout, a reconnecting or restarting runner,
    /// a runner-state lock timeout, or a refusal that states `transient`)
    /// waits. A promotion wait that already spent its budget, or a refusal
    /// that names no runner reason or substrate condition, refuses.
    pub fn for_refusal(code: &str, details: &serde_json::Value) -> Self {
        let code = ErrorCode::from_str(code);
        // Admission already consumed its entire budget. An outer wait must
        // not silently start another promotion wait.
        if code == Some(ErrorCode::RuntimePromotionWaitTimeout) {
            return Self::Refuse {
                reason: "runtime promotion wait timed out".to_string(),
            };
        }
        let reasons: Vec<&str> = [
            &details["runner_availability"]["reasons"],
            &details["readiness_reasons"],
        ]
        .into_iter()
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(serde_json::Value::as_str)
        // `reservation:<id>` names the holding reservation.
        .chain(
            details["admission_reason"]
                .as_str()
                .map(|reason| reason.split(':').next().unwrap_or(reason)),
        )
        .collect();
        let verdict = Self::for_reasons(reasons.iter().copied());
        if verdict.is_wait() {
            return verdict;
        }
        match (substrate_condition(code, details), verdict) {
            (Some(condition), _) => Self::Wait {
                reason: condition.to_string(),
            },
            (None, Self::Admit) => Self::Refuse {
                reason: "no runner admission reason recorded".to_string(),
            },
            (None, verdict) => verdict,
        }
    }

    /// The verdict for an [`Error`] refusal: [`Self::for_refusal`] over its
    /// code and details.
    pub fn for_error(error: &Error) -> Self {
        Self::for_refusal(error.code.as_str(), &error.details)
    }

    /// The bounded wait/telemetry label for one admission reason, if it
    /// names a known blocking kind. `reservation:<id>` names its holder.
    /// Callers choose their own label for an unknown reason.
    pub fn blocking_label(reason: &str) -> Option<&'static str> {
        match reason.split(':').next().unwrap_or(reason) {
            "capacity" | "capacity_reached" | "capacity_unknown" => Some("capacity"),
            "pressure" => Some("pressure"),
            "lease" | "daemon_draining" | "reservation" => Some("lease"),
            "not_connected" => Some("runner_connect"),
            _ => None,
        }
    }

    /// The reason that binds a refusal set, so every reporter names the same
    /// one. A reason waiting cannot clear binds first; then pressure, which
    /// keeps refusing after a slot frees, wins over capacity; then any other
    /// reason in the order given.
    pub fn binding_reason<'a>(reasons: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        let rank = |reason: &str| {
            if !TRANSIENT_ADMISSION_REASONS.contains(&reason) {
                0
            } else {
                match Self::blocking_label(reason) {
                    Some("pressure") => 1,
                    Some("capacity") => 2,
                    _ => 3,
                }
            }
        };
        reasons
            .into_iter()
            .enumerate()
            .min_by_key(|(index, reason)| (rank(reason), *index))
            .map(|(_, reason)| reason)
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

/// The substrate condition a refusal states that waiting clears without
/// anyone acting on the runner, if any.
fn substrate_condition(
    code: Option<ErrorCode>,
    details: &serde_json::Value,
) -> Option<&'static str> {
    if code == Some(ErrorCode::RuntimePromotionContended) {
        return Some("runtime_promotion_contended");
    }
    if details["execution_step_disposition"] == "runner_ineligible" {
        return Some("runner_ineligible");
    }
    if details["admission_wait"] == READINESS_UNOBSERVED {
        return Some(READINESS_UNOBSERVED);
    }
    if details["daemon_transport_error"]["kind"] == "timeout" {
        return Some("daemon_transport_timeout");
    }
    match details["substrate_wait"].as_str() {
        Some("runner_connect") => return Some("runner_connect"),
        Some("runner_restarting") => return Some("runner_restarting"),
        _ => {}
    }
    if details["kind"] == "runner_state_lock_timeout" {
        return Some("runner_state_lock_timeout");
    }
    // A Lab gate admission refusal states its own verdict: the submission
    // re-check can see pressure return after the controller already waited
    // it out (#18058).
    (details["transient"] == true).then_some("transient")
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
                "runner.capacity_busy",
                &serde_json::json!({"runner_availability": {"reasons": reasons}})
            )
            .is_wait());
        }
        assert!(AdmissionVerdict::for_refusal(
            "runner.capacity_busy",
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
        assert!(!AdmissionVerdict::for_refusal(
            "validation.invalid_argument",
            &serde_json::json!({})
        )
        .is_wait());
        assert_eq!(
            AdmissionVerdict::for_reasons(std::iter::empty()),
            AdmissionVerdict::Admit
        );
    }

    /// #20379: every refusal shape either former classifier accepted
    /// (`substrate_wait::is_transient_refusal` and the reason-only
    /// `for_refusal`) gets one verdict, read from the error code and details.
    #[test]
    fn every_refusal_shape_gets_one_verdict() {
        let mut reservation_hold =
            crate::runner_pressure::RunnerPressure::default().admission_refusal();
        reservation_hold.details["admission_reason"] = serde_json::json!("reservation:hold-1");
        let mut dispatch_reservation =
            crate::runner_pressure::RunnerPressure::default().admission_refusal();
        dispatch_reservation.details["admission_reason"] = serde_json::json!("reservation");
        dispatch_reservation.details["execution_step_disposition"] = serde_json::Value::Null;
        let refusal =
            |code: ErrorCode, details: serde_json::Value| Error::new(code, "refused", details);
        let invalid = ErrorCode::ValidationInvalidArgument;
        let cases = [
            ("reservation hold", reservation_hold, true),
            ("reservation reason alone", dispatch_reservation, true),
            (
                "pressure refusal",
                crate::runner_pressure::RunnerPressure::default().admission_refusal(),
                true,
            ),
            (
                "promotion contended",
                refusal(ErrorCode::RuntimePromotionContended, serde_json::json!({})),
                true,
            ),
            (
                "promotion wait timed out",
                refusal(
                    ErrorCode::RuntimePromotionWaitTimeout,
                    serde_json::json!({"admission_reason": "pressure", "transient": true}),
                ),
                false,
            ),
            (
                "runner ineligible",
                refusal(
                    invalid,
                    serde_json::json!({"execution_step_disposition": "runner_ineligible"}),
                ),
                true,
            ),
            (
                "readiness unobserved",
                refusal(
                    invalid,
                    serde_json::json!({"admission_wait": READINESS_UNOBSERVED}),
                ),
                true,
            ),
            (
                "admission timeout",
                refusal(
                    ErrorCode::InternalUnexpected,
                    serde_json::json!({"daemon_transport_error": {"kind": "timeout"}}),
                ),
                true,
            ),
            (
                "runner connect",
                refusal(
                    invalid,
                    serde_json::json!({"substrate_wait": "runner_connect"}),
                ),
                true,
            ),
            (
                "runner restarting",
                refusal(
                    invalid,
                    serde_json::json!({"substrate_wait": "runner_restarting"}),
                ),
                true,
            ),
            (
                "state lock timeout",
                refusal(
                    ErrorCode::InternalIoError,
                    serde_json::json!({"kind": "runner_state_lock_timeout"}),
                ),
                true,
            ),
            (
                "stated transient",
                refusal(
                    ErrorCode::RunnerLabTransportFailure,
                    serde_json::json!({"reasons": ["pressure"], "transient": true}),
                ),
                true,
            ),
            (
                "stated not transient",
                refusal(
                    ErrorCode::RunnerLabTransportFailure,
                    serde_json::json!({"reasons": ["not_connected"], "transient": false}),
                ),
                false,
            ),
            (
                "busy availability",
                refusal(
                    invalid,
                    serde_json::json!({"runner_availability": {"reasons": ["capacity_reached", "pressure"]}}),
                ),
                true,
            ),
            (
                "unverified readiness",
                refusal(
                    invalid,
                    serde_json::json!({"readiness_reasons": ["daemon_freshness_unavailable", "daemon_unverified"]}),
                ),
                true,
            ),
            (
                "hard availability",
                refusal(
                    invalid,
                    serde_json::json!({"runner_availability": {"reasons": ["pressure", "not_connected"]}}),
                ),
                false,
            ),
            ("no reason", refusal(invalid, serde_json::json!({})), false),
        ];
        for (name, error, waits) in cases {
            let verdict = AdmissionVerdict::for_error(&error);
            assert_eq!(verdict.is_wait(), waits, "{name}: {verdict:?}");
            assert!(verdict.reason().is_some(), "{name}: a refusal never admits");
            assert_eq!(
                AdmissionVerdict::for_refusal(error.code.as_str(), &error.details),
                verdict,
                "{name}"
            );
        }
    }
}
