use homeboy_upgrade::upgrade::RunnerDaemonDriftEntry;

pub(super) fn runner_daemon_drift_entry(
    warning: crate::RunnerStaleDaemonWarning,
) -> RunnerDaemonDriftEntry {
    let recovery_commands = warning.safe_recovery_commands();
    RunnerDaemonDriftEntry {
        session_homeboy_version: warning.session_homeboy_version,
        current_homeboy_version: warning.current_homeboy_version,
        recovery_commands,
    }
}
