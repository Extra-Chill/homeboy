//! What a non-terminal Cook is waiting on before its provider starts (#19554).
//!
//! A read-only projection over what the run already recorded: the controller
//! startup phase in `cook_progress` (with its `phase_started_at` heartbeat
//! clock), the baseline gate admission evidence the admission reports, and the
//! Lab materialization phase. Status reads it; nothing here admits, schedules
//! or writes.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::agent_task_gate::phases::format_minutes;
use crate::agent_task_lifecycle::{
    AgentTaskLifecycleStore, AgentTaskRunRecord, CONTROLLER_PRE_PROVIDER_PHASES,
};

/// The structured pre-provider wait for `record`, or `None` when the run is
/// terminal, already bound to a runner job or provider, or not in a
/// controller pre-provider phase.
///
/// The value carries `waiting_for` (a stable snake_case token), `phase`,
/// `since`, `elapsed_ms` and a human `detail`, plus `runner_id`, `command`
/// and `holder` when the run recorded them.
pub fn cook_pre_provider_wait(record: &AgentTaskRunRecord) -> Option<Value> {
    cook_pre_provider_wait_at(record, Utc::now())
}

pub fn cook_pre_provider_wait_at(record: &AgentTaskRunRecord, now: DateTime<Utc>) -> Option<Value> {
    if record.state().is_terminal()
        || record.runner_job_id().is_some()
        || !record.provider_handles.is_empty()
    {
        return None;
    }
    let metadata = &record.metadata;
    let progress = metadata.get("cook_progress").unwrap_or(&Value::Null);
    if let Some(phase @ ("source_materialization" | "materializing")) = metadata["phase"].as_str() {
        let runner = metadata["lab_staging_controller_runner_id"]
            .as_str()
            .or_else(|| record.runner_id());
        let since = metadata["phase_started_at"]
            .as_str()
            .or_else(|| progress["updated_at"].as_str());
        let detail = match runner {
            Some(runner) => format!("Lab source materialization on {runner}"),
            None => "Lab source materialization".to_string(),
        };
        let mut wait = wait_value("lab_source_materialization", phase, since, now, detail);
        wait["runner_id"] = json!(runner);
        return Some(wait);
    }
    let phase = progress["phase"].as_str()?;
    if !CONTROLLER_PRE_PROVIDER_PHASES.contains(&phase) {
        return None;
    }
    let since = progress["phase_started_at"]
        .as_str()
        .or_else(|| progress["updated_at"].as_str());
    let recorded_detail = progress["detail"].as_str().filter(|detail| {
        // The startup heartbeat's own ticker carries no reason.
        !detail.starts_with("starting; elapsed=") && !detail.starts_with("still running; elapsed=")
    });
    let with_detail = |label: &str| match recorded_detail {
        Some(detail) => format!("{label} ({detail})"),
        None => label.to_string(),
    };
    match phase {
        "baseline_gate_admission" => Some(baseline_gate_wait(progress, since, now)),
        "gate_toolchain_preflight" | "dependency_tool_preflight" => {
            let label = if phase == "gate_toolchain_preflight" {
                "gate readiness probe (gate toolchains)"
            } else {
                "gate readiness probe (dependency tools)"
            };
            Some(wait_value(
                "gate_readiness_probe",
                phase,
                since,
                now,
                with_detail(label),
            ))
        }
        "repro_base_check" => Some(wait_value(
            "repro_base_check",
            phase,
            since,
            now,
            with_detail("repro check on the base"),
        )),
        "provider_ready" | "provider_start" | "retry" | "in_flight" => Some(wait_value(
            "provider_dispatch",
            phase,
            since,
            now,
            with_detail("provider dispatch"),
        )),
        // Every other controller startup phase names itself.
        other => Some(wait_value(
            other,
            other,
            since,
            now,
            with_detail(&other.replace('_', " ")),
        )),
    }
}

/// Baseline gate admission: the gate running on which runner, or the base-gate
/// lock held by another Cook, from the evidence admission reported.
fn baseline_gate_wait(progress: &Value, since: Option<&str>, now: DateTime<Utc>) -> Value {
    let phase = "baseline_gate_admission";
    // Evidence recorded before this phase began belongs to an earlier pass.
    let evidence = progress
        .pointer("/activity/baseline_gate_admission")
        .filter(|_| {
            match (
                progress["activity_observed_at"].as_str().and_then(parse),
                since.and_then(parse),
            ) {
                (Some(observed), Some(started)) => observed >= started,
                _ => true,
            }
        });
    let Some(evidence) = evidence else {
        return wait_value(
            phase,
            phase,
            since,
            now,
            "baseline gate admission".to_string(),
        );
    };
    let command = evidence["command"].as_str();
    let runner = evidence["runner_id"].as_str();
    let mut wait = if evidence["state"] == "waiting_for_lock" {
        let holder = &evidence["holder"];
        let holder_name = holder["cook_id"]
            .as_str()
            .map(|cook| match holder["run_id"].as_str() {
                Some(run) if run != cook => format!("local Cook {cook} (run {run})"),
                _ => format!("local Cook {cook}"),
            })
            .unwrap_or_else(|| "another Cook".to_string());
        let subject = command
            .map(|command| format!("`{command}`"))
            .unwrap_or_else(|| "base gates".to_string());
        let mut wait = wait_value(
            "baseline_gate_lock",
            phase,
            since,
            now,
            format!("baseline gate lock on {subject} held by {holder_name}"),
        );
        if !holder.is_null() {
            let mut holder = holder.clone();
            holder["local"] = json!(true);
            wait["holder"] = holder;
        }
        wait
    } else {
        let subject = match (command, runner) {
            (Some(command), Some(runner)) => format!(" ({command} on {runner})"),
            (Some(command), None) => format!(" ({command})"),
            (None, Some(runner)) => format!(" (on {runner})"),
            (None, None) => String::new(),
        };
        wait_value(
            phase,
            phase,
            since,
            now,
            format!("baseline gate admission{subject}"),
        )
    };
    wait["command"] = json!(command);
    wait["runner_id"] = json!(runner);
    if let Some(index) = evidence["gate_index"].as_u64() {
        wait["gate_index"] = json!(index);
        wait["gate_count"] = evidence["gate_count"].clone();
    }
    wait
}

fn wait_value(
    waiting_for: &str,
    phase: &str,
    since: Option<&str>,
    now: DateTime<Utc>,
    detail: String,
) -> Value {
    let elapsed_ms = since
        .and_then(parse)
        .map(|since| now.signed_duration_since(since).num_milliseconds().max(0) as u64);
    json!({
        "waiting_for": waiting_for,
        "phase": phase,
        "since": since,
        "elapsed_ms": elapsed_ms,
        "detail": detail,
    })
}

fn parse(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

/// `waiting: baseline gate admission (cargo test on homeboy-lab), 21.0m`
pub fn cook_pre_provider_wait_line(wait: &Value) -> Option<String> {
    let detail = wait["detail"].as_str()?;
    Some(match wait["elapsed_ms"].as_u64() {
        Some(ms) => format!("waiting: {detail}, {}", format_minutes(ms)),
        None => format!("waiting: {detail}"),
    })
}

/// The latest heartbeat of the runner job a dispatched record is bound to, as
/// this host's daemon job store recorded it. A Lab-dispatched record keeps its
/// last controller phase (often `provider_start`); this is what shows the
/// runner is still alive. `None` for terminal or unbound records.
pub fn cook_runner_heartbeat_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Option<Value> {
    if record.state().is_terminal() {
        return None;
    }
    let evidence = crate::agent_task_lifecycle::observe_local_runner_job_in_store(store, record)?;
    Some(runner_heartbeat_value(&evidence))
}

pub(crate) fn runner_heartbeat_value(
    evidence: &crate::agent_task_lifecycle::RunnerJobEvidence,
) -> Value {
    let last_heartbeat_at = evidence
        .last_heartbeat_at_ms
        .and_then(|ms| i64::try_from(ms).ok())
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    json!({
        "runner_id": evidence.runner_id,
        "runner_job_id": evidence.runner_job_id,
        "job_status": evidence.job_status,
        "observation": evidence.observation,
        "last_heartbeat_at": last_heartbeat_at,
        "heartbeat_age_seconds": evidence.heartbeat_age_seconds,
        "source": evidence.source,
    })
}

/// `Runner heartbeat: 2026-11-29T20:43:00.000Z (12s ago, job running on homeboy-lab)`
pub fn cook_runner_heartbeat_line(heartbeat: &Value) -> Option<String> {
    let at = heartbeat["last_heartbeat_at"].as_str()?;
    let mut facts = Vec::new();
    if let Some(age) = heartbeat["heartbeat_age_seconds"].as_u64() {
        facts.push(format!("{age}s ago"));
    }
    if let Some(status) = heartbeat["job_status"].as_str() {
        match heartbeat["runner_id"].as_str() {
            Some(runner) => facts.push(format!("job {status} on {runner}")),
            None => facts.push(format!("job {status}")),
        }
    }
    Some(if facts.is_empty() {
        format!("Runner heartbeat: {at}")
    } else {
        format!("Runner heartbeat: {at} ({})", facts.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_lifecycle_contract::RunExecutionState;

    fn record(metadata: Value) -> AgentTaskRunRecord {
        let mut record = AgentTaskRunRecord::new_queued(
            "wf-cook-n0-attempt-1".to_string(),
            "plan".to_string(),
            "/plan".to_string(),
            "2026-11-29T18:50:16Z".to_string(),
        );
        record.metadata = metadata;
        record.set_state_for_test(RunExecutionState::Running);
        record
    }

    fn now() -> DateTime<Utc> {
        parse("2026-11-29T19:44:25Z").unwrap()
    }

    #[test]
    fn baseline_gate_admission_names_the_gate_and_runner() {
        let record = record(json!({"cook_progress": {
            "phase": "baseline_gate_admission",
            "phase_started_at": "2026-11-29T19:23:25Z",
            "updated_at": "2026-11-29T19:44:00Z",
            "detail": "still running; elapsed=1235s",
            "activity_observed_at": "2026-11-29T19:33:00Z",
            "activity": {"baseline_gate_admission": {
                "scope": "gate", "state": "running", "gate_index": 2, "gate_count": 2,
                "command": "cargo test --workspace --lib -q", "runner_id": "homeboy-lab",
            }},
        }}));

        let wait = cook_pre_provider_wait_at(&record, now()).expect("wait");

        assert_eq!(wait["waiting_for"], "baseline_gate_admission");
        assert_eq!(wait["phase"], "baseline_gate_admission");
        assert_eq!(wait["since"], "2026-11-29T19:23:25Z");
        assert_eq!(wait["elapsed_ms"], 1_260_000);
        assert_eq!(wait["runner_id"], "homeboy-lab");
        assert_eq!(
            cook_pre_provider_wait_line(&wait).unwrap(),
            "waiting: baseline gate admission (cargo test --workspace --lib -q on homeboy-lab), 21.0m"
        );
    }

    #[test]
    fn baseline_gate_lock_names_the_local_holder_cook() {
        let record = record(json!({"cook_progress": {
            "phase": "baseline_gate_admission",
            "phase_started_at": "2026-11-29T19:23:25Z",
            "activity_observed_at": "2026-11-29T19:23:26Z",
            "activity": {"baseline_gate_admission": {
                "scope": "gate", "state": "waiting_for_lock",
                "command": "cargo fmt --all --check", "runner_id": "homeboy-lab",
                "holder": {"cook_id": "wf-cook-n1", "run_id": "wf-cook-n1-attempt-1", "pid": 42},
            }},
        }}));

        let wait = cook_pre_provider_wait_at(&record, now()).expect("wait");

        assert_eq!(wait["waiting_for"], "baseline_gate_lock");
        assert_eq!(wait["holder"]["cook_id"], "wf-cook-n1");
        assert_eq!(wait["holder"]["local"], true);
        assert!(wait["detail"]
            .as_str()
            .unwrap()
            .contains("held by local Cook wf-cook-n1 (run wf-cook-n1-attempt-1)"));
    }

    #[test]
    fn stale_baseline_evidence_from_an_earlier_pass_is_not_reported() {
        let record = record(json!({"cook_progress": {
            "phase": "baseline_gate_admission",
            "phase_started_at": "2026-11-29T19:23:25Z",
            "activity_observed_at": "2026-11-29T18:00:00Z",
            "activity": {"baseline_gate_admission": {"state": "waiting_for_lock"}},
        }}));
        let wait = cook_pre_provider_wait_at(&record, now()).expect("wait");
        assert_eq!(wait["waiting_for"], "baseline_gate_admission");
        assert_eq!(wait["detail"], "baseline gate admission");
    }

    #[test]
    fn pre_admit_readiness_probe_is_a_gate_readiness_wait() {
        for (phase, kind) in [
            ("gate_toolchain_preflight", "gate toolchains"),
            ("dependency_tool_preflight", "dependency tools"),
        ] {
            let record = record(json!({"cook_progress": {
                "phase": phase,
                "phase_started_at": "2026-11-29T19:08:18Z",
                "detail": "still running; elapsed=60s",
            }}));
            let wait = cook_pre_provider_wait_at(&record, now()).expect("wait");
            assert_eq!(wait["waiting_for"], "gate_readiness_probe");
            assert_eq!(wait["phase"], phase);
            assert_eq!(wait["detail"], format!("gate readiness probe ({kind})"));
            assert_eq!(wait["elapsed_ms"], 2_167_000);
        }
    }

    #[test]
    fn lab_source_materialization_names_the_runner() {
        let record = record(json!({
            "runner_id": "homeboy-lab",
            "phase": "materializing",
            "phase_started_at": "2026-11-29T19:40:25Z",
            "cook_progress": {"phase": "provider_start", "phase_started_at": "2026-11-29T19:40:00Z"},
        }));
        let wait = cook_pre_provider_wait_at(&record, now()).expect("wait");
        assert_eq!(wait["waiting_for"], "lab_source_materialization");
        assert_eq!(wait["detail"], "Lab source materialization on homeboy-lab");
        assert_eq!(wait["elapsed_ms"], 240_000);
    }

    #[test]
    fn every_controller_startup_phase_has_a_wait_and_bound_or_terminal_runs_have_none() {
        for phase in CONTROLLER_PRE_PROVIDER_PHASES {
            let record = record(json!({"cook_progress": {
                "phase": phase, "phase_started_at": "2026-11-29T19:00:00Z",
            }}));
            let wait = cook_pre_provider_wait_at(&record, now()).expect(phase);
            assert!(wait["waiting_for"]
                .as_str()
                .is_some_and(|token| !token.is_empty()));
        }
        let mut bound = record(json!({
            "runner_job_id": "job-1",
            "cook_progress": {"phase": "provider_start"},
        }));
        assert!(cook_pre_provider_wait_at(&bound, now()).is_none());
        bound.metadata = json!({"cook_progress": {"phase": "baseline_gate_admission"}});
        bound.set_state_for_test(RunExecutionState::Failed);
        assert!(cook_pre_provider_wait_at(&bound, now()).is_none());
        let provider = record(json!({"cook_progress": {"phase": "provider_running"}}));
        assert!(cook_pre_provider_wait_at(&provider, now()).is_none());
    }

    #[test]
    fn runner_heartbeat_line_reports_age_and_job_status() {
        let line = cook_runner_heartbeat_line(&json!({
            "last_heartbeat_at": "2026-11-29T20:43:00.000Z",
            "heartbeat_age_seconds": 12,
            "job_status": "running",
            "runner_id": "homeboy-lab",
        }))
        .unwrap();
        assert_eq!(
            line,
            "Runner heartbeat: 2026-11-29T20:43:00.000Z (12s ago, job running on homeboy-lab)"
        );
    }
}
