//! Shared heartbeat-only stall policy and evidence for spawned and re-adopted children.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api_jobs::JobHandle;
use crate::error::Result;

pub(super) const HEARTBEAT_ONLY_STALL_POLL: Duration = Duration::from_secs(1);

/// Separates transport liveness from child work. A wrapper heartbeat is useful
/// evidence that the supervisor is alive, but it cannot extend a child's lease.
#[derive(Debug)]
pub(super) struct ExecLiveness {
    started: Instant,
    last_semantic_progress: Instant,
    last_cpu_ms: Option<u64>,
    heartbeat_count: u64,
    last_heartbeat: Option<serde_json::Value>,
    child: Option<serde_json::Value>,
    stalled: bool,
}

impl ExecLiveness {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_semantic_progress: now,
            last_cpu_ms: None,
            heartbeat_count: 0,
            last_heartbeat: None,
            child: None,
            stalled: false,
        }
    }

    pub(super) fn record_child(
        &mut self,
        pid: u32,
        process_group_id: Option<u32>,
        identity: String,
    ) {
        self.child = Some(json!({
            "pid": pid,
            "process_group_id": process_group_id,
            "identity": identity,
        }));
    }

    pub(super) fn observe(&mut self, data: &serde_json::Value, now: Instant) -> bool {
        if self.stalled {
            return false;
        }
        let phase = data.get("phase").and_then(serde_json::Value::as_str);
        // Child protocols may legitimately use a heartbeat phase. The resource
        // wrapper is identified by the process snapshot it emits.
        let wrapper_heartbeat =
            phase == Some("heartbeat") && data.pointer("/process/root_pid").is_some();
        let cpu_ms = data
            .pointer("/process/resources/cpu_user_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default()
            .saturating_add(
                data.pointer("/process/resources/cpu_system_ms")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default(),
            );
        let cpu_advanced = self.last_cpu_ms.is_some_and(|previous| cpu_ms > previous);
        if !wrapper_heartbeat || cpu_advanced {
            self.last_semantic_progress = now;
        }
        if wrapper_heartbeat {
            self.last_cpu_ms = Some(cpu_ms);
            self.heartbeat_count = self.heartbeat_count.saturating_add(1);
            self.last_heartbeat = Some(data.clone());
        }
        true
    }

    fn evidence(&self, timeout: Duration) -> serde_json::Value {
        json!({
            "classification": "heartbeat_only_stall",
            "timeout_ms": timeout.as_millis(),
            "started_elapsed_ms": self.started.elapsed().as_millis(),
            "last_semantic_progress_age_ms": self.last_semantic_progress.elapsed().as_millis(),
            "last_cpu_ms": self.last_cpu_ms,
            "heartbeat_count": self.heartbeat_count,
            "last_heartbeat": self.last_heartbeat,
            "child": self.child,
        })
    }

    pub(super) fn stall_evidence(&mut self, timeout: Duration) -> Option<Value> {
        self.select_stall(Instant::now(), timeout)
            .then(|| self.evidence(timeout))
    }

    fn select_stall(&mut self, now: Instant, timeout: Duration) -> bool {
        if self.stalled || now.duration_since(self.last_semantic_progress) < timeout {
            return false;
        }
        self.stalled = true;
        true
    }
}

pub(super) fn heartbeat_only_stall_reason(timeout: Duration) -> String {
    format!(
        "heartbeat_only_stall: no child output, semantic progress, or advancing CPU for {}s; cancellation requested so the daemon can converge",
        timeout.as_secs()
    )
}

pub(super) fn cancellation_requested(job: &JobHandle, evidence: &Value) {
    let _ = job.progress(json!({
        "phase": "heartbeat_only_stall_cancellation_requested",
        "evidence": evidence,
    }));
}

pub(super) fn reap_confirmed(job: &JobHandle, evidence: &Value, exit_code: i32) -> Result<()> {
    job.progress(json!({
        "phase": "heartbeat_only_stall_reap_confirmed",
        "evidence": evidence,
        "reap": { "confirmed": true, "exit_code": exit_code },
    }))?;
    Ok(())
}

pub(super) fn reap_unconfirmed(job: &JobHandle, evidence: &Value, error: impl std::fmt::Display) {
    let _ = job.progress(json!({
        "phase": "heartbeat_only_stall_reap_unconfirmed",
        "evidence": evidence,
        "reap_error": error.to_string(),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_only_liveness_stalls_after_the_bounded_window() {
        let start = Instant::now();
        let mut liveness = ExecLiveness::new(start);
        let heartbeat = json!({
            "phase": "heartbeat",
            "process": { "root_pid": 1, "resources": { "cpu_user_ms": 10, "cpu_system_ms": 2 } }
        });

        assert!(liveness.observe(&heartbeat, start + Duration::from_secs(1)));
        assert!(liveness.observe(&heartbeat, start + Duration::from_secs(9)));
        assert!(liveness.select_stall(start + Duration::from_secs(10), Duration::from_secs(10)));
        assert!(!liveness.observe(&heartbeat, start + Duration::from_secs(11)));
        assert!(
            heartbeat_only_stall_reason(Duration::from_secs(10)).contains("heartbeat_only_stall")
        );
    }

    #[test]
    fn heartbeat_only_stall_evidence_records_child_and_wrapper_observations() {
        let start = Instant::now();
        let mut liveness = ExecLiveness::new(start);
        liveness.record_child(42, Some(42), "starttime:7".to_string());
        liveness.observe(
            &json!({
                "phase": "heartbeat",
                "process": { "root_pid": 42, "resources": { "cpu_user_ms": 7, "cpu_system_ms": 3 } }
            }),
            start + Duration::from_secs(1),
        );

        let evidence = liveness.evidence(Duration::from_secs(10));
        assert_eq!(evidence["classification"], "heartbeat_only_stall");
        assert_eq!(evidence["child"]["pid"], 42);
        assert_eq!(evidence["heartbeat_count"], 1);
        assert_eq!(evidence["last_cpu_ms"], 10);
    }

    #[test]
    fn semantic_output_and_advancing_cpu_protect_long_running_work() {
        let start = Instant::now();
        let mut liveness = ExecLiveness::new(start);
        let heartbeat = |cpu| {
            json!({
                "phase": "heartbeat",
                "process": { "root_pid": 1, "resources": { "cpu_user_ms": cpu, "cpu_system_ms": 0 } }
            })
        };

        assert!(liveness.observe(&heartbeat(10), start + Duration::from_secs(9)));
        assert!(liveness.observe(&heartbeat(11), start + Duration::from_secs(18)));
        assert!(!liveness.select_stall(start + Duration::from_secs(20), Duration::from_secs(10)));
        assert!(liveness.observe(
            &json!({ "phase": "child_output", "message": "working" }),
            start + Duration::from_secs(29)
        ));
        assert!(!liveness.select_stall(start + Duration::from_secs(30), Duration::from_secs(10)));
    }

    #[test]
    fn selected_stall_wins_the_progress_cancellation_race() {
        let start = Instant::now();
        let mut liveness = ExecLiveness::new(start);
        assert!(liveness.select_stall(start + Duration::from_secs(10), Duration::from_secs(10)));
        assert!(liveness.stalled);
        assert!(!liveness.observe(
            &json!({ "phase": "child_output" }),
            start + Duration::from_secs(10)
        ));
        assert!(!liveness.select_stall(start + Duration::from_secs(11), Duration::from_secs(10)));
    }
}
