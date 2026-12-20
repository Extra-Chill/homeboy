use homeboy::core::{error::posix_quote_arg, redaction::redact_string};
use homeboy::runner::lab_capacity::GateCpuReserve;
use homeboy::runner::runners::RunnerAdmissionSummary;
use homeboy_engine_primitives::text::truncate_chars;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(super) struct RunnerStatusHealth {
    connected: bool,
    eligible: bool,
    ineligible_reason: Option<String>,
    daemon_version: Option<String>,
    controller_version: String,
    healthy: bool,
    pub(super) verdict: String,
}

impl RunnerStatusHealth {
    pub(super) fn from_admission(
        summary: &RunnerAdmissionSummary,
        daemon_version: Option<&str>,
        capacity: Option<usize>,
    ) -> Self {
        let blocker = admission_blocker(summary);
        Self {
            connected: summary.connected,
            eligible: summary.accepting_jobs,
            ineligible_reason: blocker.map(str::to_string),
            daemon_version: daemon_version.map(redact_string),
            controller_version: homeboy_product_identity::build_identity().version,
            healthy: blocker.is_none(),
            verdict: admission_verdict(summary, daemon_version, capacity, None),
        }
    }

    pub(super) fn controller_local(id: &str) -> Self {
        Self {
            connected: false,
            eligible: false,
            ineligible_reason: Some("controller_local".to_string()),
            daemon_version: None,
            controller_version: homeboy_product_identity::build_identity().version,
            healthy: true,
            verdict: local_verdict(id),
        }
    }
}

fn admission_blocker(summary: &RunnerAdmissionSummary) -> Option<&str> {
    if !summary.connected {
        return Some("not_connected");
    }
    if summary.accepting_jobs {
        return None;
    }
    if let Some(reason) = summary.reasons.first() {
        return Some(reason);
    }
    Some(if !summary.daemon_compatible {
        "stale_daemon"
    } else if !summary.daemon_fresh {
        "daemon_not_fresh"
    } else if summary.held_slot_count.is_none() {
        "active_jobs_unavailable"
    } else {
        "not_accepting_jobs"
    })
}

pub(super) fn admission_verdict(
    summary: &RunnerAdmissionSummary,
    daemon_version: Option<&str>,
    capacity: Option<usize>,
    gate_cpu_reserve: Option<&GateCpuReserve>,
) -> String {
    let id = &summary.runner_id;
    if let Some(blocker) = admission_blocker(summary) {
        let detail = if summary.connected {
            "runner is not ready to accept jobs"
        } else {
            "runner daemon is disconnected"
        };
        let fallback = inspect_command(id);
        let fix = summary
            .next_action
            .as_deref()
            .filter(|action| action.starts_with("homeboy "))
            .unwrap_or(&fallback);
        return unhealthy_verdict(id, blocker, detail, fix);
    }
    let slots = capacity
        .zip(summary.held_slot_count)
        .map(|(total, held)| {
            let free = total.saturating_sub(held);
            if let Some(reserve) =
                gate_cpu_reserve.filter(|reserve| free > 0 && reserve.blocked_weights().is_some())
            {
                format!(
                    ", {free}/{total} slots free, gate CPU {}/{} reserved",
                    reserve.reserved, reserve.cpus
                )
            } else {
                format!(", {free}/{total} free")
            }
        })
        .unwrap_or_default();
    format!(
        "{}: healthy (connected, ready{slots}, daemon {})",
        one_line(id),
        one_line(daemon_version.unwrap_or("unknown")),
    )
}

pub(super) fn local_verdict(id: &str) -> String {
    format!("{}: healthy (controller-local)", one_line(id))
}

pub(super) fn unhealthy_verdict(id: &str, check: &str, detail: &str, fix: &str) -> String {
    format!(
        "{}: unhealthy: {} ({}); fix: {}",
        one_line(id),
        one_line(check),
        one_line(detail),
        one_line(fix),
    )
}

pub(super) fn inspect_command(id: &str) -> String {
    format!("homeboy runner doctor {} --full", posix_quote_arg(id))
}

fn one_line(value: &str) -> String {
    let redacted = redact_string(value);
    truncate_chars(
        &redacted.replace(['\r', '\n', '\u{2028}', '\u{2029}'], " "),
        256,
        "...",
    )
}
