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
    vec![
        controller_daemon_skew_check(handshake, runner_id),
        daemon_command_check(local_version, handshake, runner_id),
    ]
}

fn daemon_command_check(
    local_version: &str,
    handshake: &homeboy_lab_contract::LabCapabilityHandshake,
    runner_id: &str,
) -> RunnerCheck {
    const ID: &str = "homeboy.daemon_command";
    let daemon = normalize_homeboy_build_identity(&handshake.daemon.build_identity);
    let command = normalize_homeboy_build_identity(&handshake.runner_command.build_identity);
    let details = BTreeMap::from([
        ("daemon_build_identity".to_string(), daemon.to_string()),
        (
            "homeboy_path_build_identity".to_string(),
            command.to_string(),
        ),
    ]);
    if !daemon.is_empty() && daemon == command {
        return ok_with_details(
            ID,
            format!("daemon Homeboy {daemon} matches homeboy_path Homeboy {command}"),
            details,
        );
    }
    error(
        ID,
        format!("daemon Homeboy {daemon} differs from homeboy_path Homeboy {command}"),
        Some(format!(
            "Converge the configured binary and daemon with `homeboy runner refresh-homeboy {} --ref v{local_version}`; upgrade the controller first if the runner is newer, or use runner dev-sync for unreleased builds",
            posix_quote_arg(runner_id),
        )),
        details,
    )
    .with_action(RunnerRepairAction::RefreshHomeboy {
        git_ref: Some(format!("v{local_version}")),
        allow_downgrade: false,
    })
}

/// Controller/daemon skew comes from the shared runner skew verdict, so doctor,
/// `runner list`, `agent-task capacity`, and the Cook refusal agree on which
/// side differs and how to converge.
fn controller_daemon_skew_check(
    handshake: &homeboy_lab_contract::LabCapabilityHandshake,
    runner_id: &str,
) -> RunnerCheck {
    const ID: &str = "homeboy.controller_daemon";
    let controller = normalize_homeboy_build_identity(&handshake.controller.build_identity);
    let daemon = normalize_homeboy_build_identity(&handshake.daemon.build_identity);
    let details = BTreeMap::from([
        (
            "controller_build_identity".to_string(),
            controller.to_string(),
        ),
        ("daemon_build_identity".to_string(), daemon.to_string()),
    ]);
    let Some(skew) = runner::RunnerVersionSkew::compare(controller, daemon) else {
        return error(
            ID,
            format!(
                "controller Homeboy {controller} and daemon Homeboy {daemon} could not be compared"
            ),
            Some("Restore runner connectivity and re-run doctor".to_string()),
            details,
        );
    };
    let contract = |identity: &homeboy_lab_contract::LabRuntimeIdentity| {
        identity
            .lab_contract_version
            .unwrap_or(homeboy_lab_contract::LAB_CONTRACT_VERSION)
    };
    let skew = if contract(&handshake.controller) != contract(&handshake.daemon) {
        skew.with_lab_contract_mismatch()
    } else {
        skew
    };
    let Some(explanation) = skew.explanation(runner_id) else {
        return ok_with_details(
            ID,
            format!("controller Homeboy {controller} matches daemon Homeboy {daemon}"),
            details,
        );
    };
    let check = error(
        ID,
        format!("skew={skew}: {explanation}"),
        skew.next_action(runner_id),
        details,
    );
    // Only a daemon behind the controller's release converges by refreshing
    // the runner; any other skew is converged on the controller side.
    match skew.runner_refresh_ref() {
        Some(git_ref) => check.with_action(RunnerRepairAction::RefreshHomeboy {
            git_ref: Some(git_ref),
            allow_downgrade: false,
        }),
        None => check,
    }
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

pub(super) fn shared_daemon_store(
    peers: &[homeboy::core::daemon::store_peers::StorePeer],
) -> Option<RunnerCheck> {
    if peers.len() < 2 {
        return None;
    }
    let owners = peers
        .iter()
        .map(|peer| {
            format!(
                "pid {} ({})",
                peer.pid,
                peer.service.as_deref().unwrap_or("no runner service")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(warning(
        "daemon.shared_store",
        format!("Multiple Homeboy daemons have the same SQLite store open: {owners}"),
        Some("Keep the owning runner service and stop the duplicate daemon through its own state directory after checking its jobs".into()),
    ))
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
