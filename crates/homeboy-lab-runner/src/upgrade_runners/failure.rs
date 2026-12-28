use super::*;
use homeboy_upgrade::upgrade::RunnerUpgradeEntry;

pub(super) fn runner_upgrade_recovery_command(runner_id: &str) -> String {
    format!(
        "homeboy upgrade --runner-only --upgrade-runner {}",
        shell_arg(runner_id)
    )
}

/// Builds a non-recoverable runner upgrade failure entry, preserving every
/// `RunnerUpgradeEntry` field at its canonical "failed before completion" value.
/// Recovery commands are assigned by the caller for the phase that failed.
///
/// The caller is responsible for assigning `previous_version`, which is left as
/// `None` here so the surrounding flow can move it in once.
pub fn runner_upgrade_failure_entry(
    runner_id: &str,
    homeboy_path: String,
    previous_version: Option<String>,
    exit_code: i32,
    detail: String,
) -> RunnerUpgradeEntry {
    RunnerUpgradeEntry {
        runner_id: runner_id.to_string(),
        homeboy_path,
        success: false,
        upgraded: false,
        previous_version,
        new_version: None,
        bare_homeboy_version: None,
        path_drift: None,
        recovery_commands: Vec::new(),
        extensions_synced: Vec::new(),
        extensions_skipped: Vec::new(),
        extensions_failed: Vec::new(),
        stale_daemon: None,
        daemon_previous_version: None,
        daemon_new_version: None,
        readopted_jobs: 0,
        service_binaries: Vec::new(),
        path_binaries: Vec::new(),
        exit_code,
        detail,
    }
}
