use super::*;
use homeboy::core::error::posix_quote_arg;
use std::collections::BTreeSet;
use types::{RunnerCheck, RunnerDoctorStatus, RunnerRepairAction, ToolProbe};

pub(crate) fn staging_has_capacity(disk: &types::DiskProbe) -> bool {
    use homeboy::runner::staging_temp::{MIN_STAGING_FREE_BYTES, MIN_STAGING_FREE_RATIO};
    disk.available_mb.saturating_mul(1024 * 1024) >= MIN_STAGING_FREE_BYTES
        && (disk.total_mb == 0
            || disk.available_mb as f64 / disk.total_mb as f64 >= MIN_STAGING_FREE_RATIO)
}

pub(crate) fn tool_check(spec: RunnerToolSpec, probe: &ToolProbe) -> RunnerCheck {
    if probe.available {
        ok(
            spec.check_id,
            format!("{} is available", spec.command),
            None,
        )
    } else if probe.probe_failed {
        // The lookup never reached a verdict, so neither "found" nor "missing"
        // is a truthful message. Report the probe failure and hand the operator
        // the reason instead of a remediation for a tool that may be installed.
        error(
            spec.check_id,
            format!(
                "{} could not be probed: {}",
                spec.command,
                probe_reason(probe)
            ),
            Some(PROBE_FAILURE_REMEDIATION.to_string()),
            probe_details(probe),
        )
    } else if spec.required {
        error(
            spec.check_id,
            format!("{} is required but was not found", spec.command),
            Some(spec.remediation.to_string()),
            BTreeMap::new(),
        )
    } else {
        warning(
            spec.check_id,
            format!("{} was not found", spec.command),
            Some(spec.remediation.to_string()),
        )
    }
}

pub(crate) const PROBE_FAILURE_REMEDIATION: &str =
    "The tool lookup itself failed, so the tool may well be installed. Fix the reported environment or shell error, then re-run doctor.";

fn probe_reason(probe: &ToolProbe) -> &str {
    probe
        .error
        .as_deref()
        .unwrap_or("the tool lookup failed without a reason")
}

fn probe_details(probe: &ToolProbe) -> BTreeMap<String, String> {
    let mut details = BTreeMap::new();
    if let Some(error) = &probe.error {
        details.insert("probe_error".to_string(), error.clone());
    }
    details
}

/// One declared egress endpoint's reachability from the runner.
pub(crate) fn egress_check(
    endpoint: &homeboy::agents::agent_task_gate::egress::GateEgressEndpoint,
    reachable: bool,
    error: Option<&str>,
) -> RunnerCheck {
    let id = format!("egress.{endpoint}");
    let mut details = BTreeMap::new();
    details.insert("endpoint".to_string(), endpoint.to_string());
    if reachable {
        return ok_with_details(id, format!("Runner reaches {endpoint}"), details);
    }
    if let Some(reason) = error {
        details.insert("error".to_string(), reason.to_string());
    }
    self::error(
        id,
        format!("Runner cannot reach {endpoint}"),
        Some(format!(
            "Allow outbound TCP to {endpoint} in the runner's egress policy, or run gates that declare it with --placement local"
        )),
        details,
    )
}

pub(crate) fn required_tool_check(command: &str, probe: &ToolProbe) -> RunnerCheck {
    let mut details = BTreeMap::new();
    details.insert("command".to_string(), command.to_string());
    if let Some(path) = &probe.path {
        details.insert("path".to_string(), path.clone());
    }

    if probe.available {
        ok_with_details(
            format!("tool.required.{command}"),
            format!("Required runner tool {command} is available"),
            details,
        )
    } else if probe.probe_failed {
        details.extend(probe_details(probe));
        error(
            format!("tool.required.{command}"),
            format!(
                "Required runner tool {command} could not be probed: {}",
                probe_reason(probe)
            ),
            Some(PROBE_FAILURE_REMEDIATION.to_string()),
            details,
        )
    } else {
        error(
            format!("tool.required.{command}"),
            format!("Required runner tool {command} was not found"),
            Some(format!(
                "Install {command} on the runner and ensure it is on PATH, or remove it from the provider preflight requirements"
            )),
            details,
        )
    }
}

pub(crate) fn playwright_check(playwright: bool, browser_ready: bool) -> RunnerCheck {
    match (playwright, browser_ready) {
        (true, true) => ok(
            "playwright.browser_ready",
            "Playwright CLI and browser cache are detectable".to_string(),
            None,
        ),
        (true, false) => warning(
            "playwright.browser_ready",
            "Playwright CLI is available but browser readiness was not detected".to_string(),
            Some(
                "Run `playwright install` in the relevant project if browser traces fail"
                    .to_string(),
            ),
        ),
        (false, true) => warning(
            "playwright.browser_ready",
            "Browser cache is present but Playwright CLI was not found".to_string(),
            Some("Install Playwright CLI in the runner environment".to_string()),
        ),
        (false, false) => warning(
            "playwright.browser_ready",
            "Playwright/browser readiness was not detected".to_string(),
            Some("Install Playwright and browser binaries for browser-backed traces".to_string()),
        ),
    }
}

pub(crate) fn headed_browser_check(
    headed_browser_ready: bool,
    display_ready: bool,
    xvfb_ready: bool,
) -> RunnerCheck {
    let mut details = BTreeMap::new();
    details.insert("display_ready".to_string(), display_ready.to_string());
    details.insert("xvfb_ready".to_string(), xvfb_ready.to_string());
    if headed_browser_ready {
        ok_with_details(
            "browser.headed_ready",
            "Display or Xvfb support is available for headed browser workloads".to_string(),
            details,
        )
    } else {
        warning_with_details(
            "browser.headed_ready",
            "No DISPLAY or Xvfb support was detected for headed browser workloads".to_string(),
            Some("Install xvfb/xvfb-run on Linux runners or run Electron/Chromium workloads in headless/Ozone mode".to_string()),
            details,
        )
    }
}

pub(crate) fn path_writable_check(
    id: &'static str,
    writable: bool,
    path: &Path,
    remediation: &str,
) -> RunnerCheck {
    let mut details = BTreeMap::new();
    details.insert("path".to_string(), common::display_path(path));
    if writable {
        ok_with_details(
            id,
            "Path is writable by the runner user".to_string(),
            details,
        )
    } else {
        error(
            id,
            "Path is not writable by the runner user".to_string(),
            Some(remediation.to_string()),
            details,
        )
    }
}

pub(crate) fn homeboy_version_skew_checks(
    local_version: &str,
    handshake: &homeboy_lab_contract::LabCapabilityHandshake,
    runner_id: &str,
) -> Vec<RunnerCheck> {
    [
        ("homeboy.controller_daemon", "controller", &handshake.controller, "daemon", &handshake.daemon),
        ("homeboy.daemon_command", "daemon", &handshake.daemon, "homeboy_path", &handshake.runner_command),
    ].into_iter().map(|(id, left_name, left, right_name, right)| {
        let left = normalize_homeboy_build_identity(&left.build_identity);
        let right = normalize_homeboy_build_identity(&right.build_identity);
        let details = BTreeMap::from([
            (format!("{left_name}_build_identity"), left.to_string()),
            (format!("{right_name}_build_identity"), right.to_string()),
        ]);
        if !left.is_empty() && left == right {
            ok_with_details(id, format!("{left_name} Homeboy {left} matches {right_name} Homeboy {right}"), details)
        } else {
            error(id, format!("{left_name} Homeboy {left} differs from {right_name} Homeboy {right}"), Some(format!(
                "Converge the configured binary and daemon with `homeboy runner refresh-homeboy {} --ref v{local_version}`; upgrade the controller first if the runner is newer, or use runner dev-sync for unreleased builds",
                posix_quote_arg(runner_id),
            )), details).with_action(RunnerRepairAction::RefreshHomeboy {
                git_ref: Some(format!("v{local_version}")), allow_downgrade: false,
            })
        }
    }).collect()
}

fn normalize_homeboy_build_identity(identity: &str) -> &str {
    let identity = identity.trim();
    identity
        .strip_prefix("homeboy")
        .filter(|suffix| suffix.is_empty() || suffix.starts_with(char::is_whitespace))
        .unwrap_or(identity)
        .trim()
}

pub fn ok(id: impl Into<String>, message: String, remediation: Option<String>) -> RunnerCheck {
    RunnerCheck {
        id: id.into(),
        status: RunnerDoctorStatus::Ok,
        message,
        remediation,
        remediation_action: None,
        details: BTreeMap::new(),
    }
}

pub fn warning(id: impl Into<String>, message: String, remediation: Option<String>) -> RunnerCheck {
    RunnerCheck {
        id: id.into(),
        status: RunnerDoctorStatus::Warning,
        message,
        remediation,
        remediation_action: None,
        details: BTreeMap::new(),
    }
}

pub(super) fn warning_with_details(
    id: impl Into<String>,
    message: String,
    remediation: Option<String>,
    details: BTreeMap<String, String>,
) -> RunnerCheck {
    RunnerCheck {
        id: id.into(),
        status: RunnerDoctorStatus::Warning,
        message,
        remediation,
        remediation_action: None,
        details,
    }
}

pub fn error(
    id: impl Into<String>,
    message: String,
    remediation: Option<String>,
    details: BTreeMap<String, String>,
) -> RunnerCheck {
    RunnerCheck {
        id: id.into(),
        status: RunnerDoctorStatus::Error,
        message,
        remediation,
        remediation_action: None,
        details,
    }
}

pub fn overall_status(checks: &[RunnerCheck]) -> RunnerDoctorStatus {
    if checks
        .iter()
        .any(|check| check.status == RunnerDoctorStatus::Error)
    {
        RunnerDoctorStatus::Error
    } else if checks
        .iter()
        .any(|check| check.status == RunnerDoctorStatus::Warning)
    {
        RunnerDoctorStatus::Warning
    } else {
        RunnerDoctorStatus::Ok
    }
}

pub(crate) fn lab_offload_status(
    checks: &[RunnerCheck],
    eligible_provider_ids: &[String],
) -> (RunnerDoctorStatus, types::RunnerDoctorProviderReadiness) {
    let mut live_auth_ready = BTreeSet::new();
    let mut blocked = BTreeSet::new();
    let mut has_runner_error = false;
    let mut has_warning = false;

    for check in checks {
        if check.status == RunnerDoctorStatus::Warning {
            has_warning = true;
        }
        if check.status != RunnerDoctorStatus::Error {
            if check.status == RunnerDoctorStatus::Ok
                && check.details.get("readiness_scope").map(String::as_str) == Some("live_auth")
                && check
                    .details
                    .get("provider_id")
                    .is_some_and(|provider_id| eligible_provider_ids.contains(provider_id))
            {
                live_auth_ready.insert(check.details["provider_id"].clone());
            }
            continue;
        }
        let Some(provider_id) = check.details.get("provider_id") else {
            has_runner_error = true;
            continue;
        };
        if eligible_provider_ids.iter().any(|id| id == provider_id) {
            blocked.insert(provider_id.clone());
        }
    }

    if has_runner_error {
        blocked.extend(eligible_provider_ids.iter().cloned());
    }

    // A failed substrate or auth observation always dominates a successful
    // probe, including when independently bounded probes complete out of order.
    let ready_for = eligible_provider_ids
        .iter()
        .filter(|id| live_auth_ready.contains(*id) && !blocked.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    let blocked_for = eligible_provider_ids
        .iter()
        .filter(|id| blocked.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    let unverified_for = eligible_provider_ids
        .iter()
        .filter(|id| !live_auth_ready.contains(*id) && !blocked.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    let unverified_remediation = (!unverified_for.is_empty()).then(|| {
        "Provider authentication is unverified because runner doctor cannot select a model. Run the selected task's normal preflight; doctor never changes credentials.".to_string()
    });

    let status = if has_runner_error || (!blocked_for.is_empty() && ready_for.is_empty()) {
        RunnerDoctorStatus::Error
    } else if has_warning || !unverified_for.is_empty() {
        RunnerDoctorStatus::Warning
    } else {
        RunnerDoctorStatus::Ok
    };
    (
        status,
        types::RunnerDoctorProviderReadiness {
            ready_for,
            blocked_for,
            unverified_for,
            unverified_remediation,
        },
    )
}

pub(super) fn ok_with_details(
    id: impl Into<String>,
    message: String,
    details: BTreeMap<String, String>,
) -> RunnerCheck {
    RunnerCheck {
        id: id.into(),
        status: RunnerDoctorStatus::Ok,
        message,
        remediation: None,
        remediation_action: None,
        details,
    }
}

/// The runner unit's systemd account (#18538): a unit that is not running
/// names its state, result, restart count and first start error, so doctor
/// explains a down runner instead of only reporting it unreachable.
pub(crate) fn runner_unit_check(
    runner_id: &str,
    probe: std::result::Result<homeboy::runner::RunnerUnitState, String>,
) -> RunnerCheck {
    let unit = match probe {
        Ok(unit) => unit,
        Err(reason) => {
            return warning(
                "runner.unit",
                format!("Runner unit state could not be read: {reason}"),
                None,
            )
        }
    };
    let mut details = BTreeMap::from([
        ("active_state".to_string(), unit.active_state.clone()),
        ("sub_state".to_string(), unit.sub_state.clone()),
        ("result".to_string(), unit.result.clone()),
        ("n_restarts".to_string(), unit.n_restarts.to_string()),
    ]);
    if unit.running() {
        return ok_with_details(
            "runner.unit",
            format!("Runner unit is running: {}", unit.summary()),
            details,
        );
    }
    let error_line = unit
        .last_error
        .as_deref()
        .map(|error| format!("; start error: {error}"))
        .unwrap_or_default();
    if let Some(start_error) = &unit.last_error {
        details.insert("start_error".to_string(), start_error.clone());
    }
    error(
        "runner.unit",
        format!("Runner unit is not running: {}{error_line}", unit.summary()),
        Some(format!("homeboy runner connect {runner_id}")),
        details,
    )
}
