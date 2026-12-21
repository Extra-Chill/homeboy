use super::{checks, common, types::RunnerCheck, RunnerSession, SshClient};
use homeboy::core::error::posix_quote_arg;
use std::collections::BTreeMap;

pub(super) fn probe(
    client: &SshClient,
    runner_id: &str,
    homeboy_command: &str,
    session: &RunnerSession,
) -> RunnerCheck {
    let path = homeboy_lab_runner::daemon_api_get_for_session_with_timeout(
        session,
        "/config/paths",
        std::time::Duration::from_secs(2),
    )
    .ok()
    .and_then(|value| value["daemon_jobs"].as_str().map(posix_quote_arg));
    let command = common::shell_path_expr(homeboy_command);
    let daemon = session
        .remote_daemon_pid
        .filter(|pid| *pid > 0)
        .map(|pid| format!("/proc/{pid}/exe"));
    let recorded = path.and_then(|path| {
        // Existing hosts can use SQLite even if both binaries predate the
        // metadata query. Newer binaries don't require an external tool.
        let daemon_query = daemon.as_ref().map_or_else(String::new, |daemon| {
            format!("{daemon} --recorded-observation-schema-version {path} 2>/dev/null || ")
        });
        schema_line(client, &format!(
            "sqlite3 -batch -init /dev/null -readonly -cmd '.timeout 500' {path} 'SELECT MAX(version) FROM schema_migrations' 2>/dev/null || \
             {daemon_query}{command} --recorded-observation-schema-version {path}"
        ))
    });
    let daemon = daemon
        .and_then(|daemon| schema_line(client, &format!("{daemon} --observation-schema-version")));
    let command = schema_line(client, &format!("{command} --observation-schema-version"));
    check(runner_id, recorded, daemon, command)
}

fn schema_line(client: &SshClient, command: &str) -> Option<i64> {
    common::remote_line(client, command)?
        .parse::<i64>()
        .ok()
        .filter(|&version| version > 0)
}

fn check(
    runner_id: &str,
    recorded: Option<i64>,
    daemon: Option<i64>,
    command: Option<i64>,
) -> RunnerCheck {
    const ID: &str = "homeboy.observation_schema";
    let label =
        |version: Option<i64>| version.map_or_else(|| "unknown".to_string(), |v| v.to_string());
    let details = BTreeMap::from([
        ("recorded_schema_version".to_string(), label(recorded)),
        ("daemon_schema_version".to_string(), label(daemon)),
        ("homeboy_path_schema_version".to_string(), label(command)),
    ]);
    let remediation = format!("Upgrade the controller to a build that supports the runner store, then run `homeboy runner refresh-homeboy {}`", posix_quote_arg(runner_id));
    let message = format!(
        "Runner store records schema {}; daemon supports {}; homeboy_path supports {}",
        label(recorded),
        label(daemon),
        label(command)
    );
    if let Some(recorded) = recorded {
        if [daemon, command]
            .into_iter()
            .flatten()
            .any(|supported| supported != recorded)
        {
            return checks::error(ID, message, Some(remediation), details);
        }
        if daemon.is_some() && command.is_some() {
            return checks::ok_with_details(ID, message, details);
        }
    }
    let mut warning = checks::warning(
        ID,
        format!("Could not verify runner store schema compatibility: {message}"),
        Some(remediation),
    );
    warning.details = details;
    warning
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::runner::doctor::RunnerDoctorStatus;

    #[test]
    fn runner_doctor_store_schema_checks_both_binaries() {
        for (daemon, command) in [(Some(32), Some(33)), (Some(33), Some(32)), (Some(32), None)] {
            let check = check("lab", Some(33), daemon, command);
            assert_eq!(check.status, RunnerDoctorStatus::Error);
            assert_eq!(check.details["recorded_schema_version"], "33");
            assert!(check
                .remediation
                .unwrap()
                .contains("homeboy runner refresh-homeboy"));
        }
        assert_eq!(
            check("lab", Some(33), Some(33), Some(33)).status,
            RunnerDoctorStatus::Ok
        );
        assert_eq!(
            check("lab", Some(33), None, Some(33)).status,
            RunnerDoctorStatus::Warning
        );
    }
}
