//! The one durable record of work waiting in `pending_resource_admission`
//! (#20386).
//!
//! A daemon admission hold, a daemon-draining submission receipt, a Cook
//! driver retrying Lab admission and an execution step whose Lab readiness is
//! unobserved all record the same wait. [`PendingAdmission::record`] is the
//! one writer of that record and [`PendingAdmission::read`] the one reader,
//! so status, diagnose and the summary name the same reason. The reason is
//! written as `pending_admission_reason`; records persisted before this owner
//! named it `reason` or `blocker` and still read.
use serde::Serialize;
use serde_json::{json, Value};

/// The `status` of a pending admission record.
pub const PENDING_RESOURCE_ADMISSION: &str = "pending_resource_admission";

/// Earlier keys a persisted record named its reason under, newest first.
const LEGACY_REASON_KEYS: [&str; 2] = ["reason", "blocker"];

/// Work held in `pending_resource_admission`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PendingAdmission {
    /// Why admission is held (`pressure`, `daemon_draining`, …).
    #[serde(
        rename = "pending_admission_reason",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<String>,
    /// The host whose admission holds the work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// What must happen before the work is admitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    /// When the wait started (RFC 3339).
    #[serde(rename = "started_at", skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl PendingAdmission {
    /// A wait held for `reason`.
    pub fn held(reason: Option<impl Into<String>>) -> Self {
        Self {
            reason: reason.map(Into::into),
            ..Self::default()
        }
    }

    /// The durable record: `status`, the typed fields, and the writer's own
    /// evidence fields from `extra` (an object). Typed fields win.
    pub fn record(&self, extra: Value) -> Value {
        let mut record = match extra {
            Value::Object(fields) => fields,
            _ => serde_json::Map::new(),
        };
        if let Ok(Value::Object(fields)) = serde_json::to_value(self) {
            record.extend(fields);
        }
        record.insert("status".to_string(), json!(PENDING_RESOURCE_ADMISSION));
        Value::Object(record)
    }

    /// Whether a daemon admission `reason` holds work on host load/IO/memory
    /// pressure rather than on a slot or lane (#20561). Phase timing splits
    /// `pressure_wait` from `capacity_wait` on this answer.
    pub fn is_pressure_reason(reason: &str) -> bool {
        reason == "pressure" || reason == crate::lab_capacity::GATE_LOAD_REASON
    }

    /// Whether `data` is a pending admission record.
    pub fn is_pending(data: &Value) -> bool {
        data["status"] == PENDING_RESOURCE_ADMISSION
    }

    /// The wait `data` records, or `None` when it records no pending
    /// admission.
    pub fn read(data: &Value) -> Option<Self> {
        if !Self::is_pending(data) {
            return None;
        }
        let text = |key: &str| data[key].as_str().map(str::to_string);
        Some(Self {
            reason: Self::reason_of(data).map(str::to_string),
            host: text("host"),
            waiting_for: text("waiting_for"),
            since: text("started_at"),
        })
    }

    /// The admission reason `data` names under the current key or a legacy
    /// one (`reason`, a `blocker` string, or a `blocker.code`).
    pub fn reason_of(data: &Value) -> Option<&str> {
        std::iter::once("pending_admission_reason")
            .chain(LEGACY_REASON_KEYS)
            .find_map(|key| data[key].as_str())
            .or_else(|| data["blocker"]["code"].as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_admission_reads_every_legacy_shape_and_round_trips() {
        let draining = PendingAdmission {
            reason: Some("daemon_draining".into()),
            waiting_for: Some("daemon_replacement".into()),
            ..PendingAdmission::default()
        };
        let pressure = PendingAdmission {
            reason: Some("pressure".into()),
            host: Some("controller".into()),
            ..PendingAdmission::default()
        };
        let unobserved =
            PendingAdmission::held(Some(crate::parsed_command_preflight::READINESS_UNOBSERVED));
        let driver = PendingAdmission {
            reason: Some("capacity_reached".into()),
            since: Some("2026-12-08T00:00:00Z".into()),
            ..PendingAdmission::default()
        };
        let status = PENDING_RESOURCE_ADMISSION;
        // Shapes persisted before the owner, one per former reason key.
        let legacy = [
            (
                json!({"status": status, "reason": "daemon_draining", "waiting_for": "daemon_replacement"}),
                &draining,
            ),
            (
                json!({"status": status, "pending_admission_reason": "pressure", "host": "controller", "message": "queued"}),
                &pressure,
            ),
            (
                json!({"status": status, "reason": unobserved.reason, "consecutive_observations": 2}),
                &unobserved,
            ),
            (
                json!({"status": status, "started_at": driver.since, "blocker": "capacity_reached", "owner": {}}),
                &driver,
            ),
        ];
        for (persisted, expected) in legacy {
            assert_eq!(
                PendingAdmission::read(&persisted).as_ref(),
                Some(expected),
                "{persisted}"
            );
        }
        for wait in [&draining, &pressure, &unobserved, &driver] {
            let record = wait.record(json!({"status": "other", "evidence": 1}));
            assert_eq!(record["status"], status);
            assert_eq!(record["evidence"], 1);
            assert_eq!(PendingAdmission::read(&record).as_ref(), Some(wait));
        }
        assert_eq!(
            PendingAdmission::reason_of(&json!({"blocker": {"code": "pressure"}})),
            Some("pressure")
        );
        // The report names the reservation id as `blocker`; the reason wins.
        assert_eq!(
            PendingAdmission::reason_of(
                &json!({"blocker": "res-1", "pending_admission_reason": "reservation"})
            ),
            Some("reservation")
        );
        assert_eq!(PendingAdmission::read(&json!({"status": "admitted"})), None);
    }
}
