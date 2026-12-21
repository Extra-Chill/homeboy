use super::types::RunnerCheck;
use super::{checks, common, RunnerSession, SshClient};
use homeboy::core::error::posix_quote_arg;
use std::collections::BTreeMap;
use std::time::Duration;

const CHECK: &str = "homeboy.store_schema";

pub(super) fn probe(
    client: &SshClient,
    runner_id: &str,
    session: &RunnerSession,
    homeboy_command: &str,
) -> RunnerCheck {
    // Ask the live daemon for the actual database path. Neither the controller's
    // filename nor the SSH login's data-root environment necessarily matches it.
    let timeout = client
        .remaining_probe_budget()
        .unwrap_or(Duration::from_secs(3));
    let Some(path) = (|| {
        if timeout.is_zero() {
            return None;
        }
        let url = session.local_url.as_deref()?;
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(timeout.min(Duration::from_secs(3)))
            .build()
            .ok()?
            .get(format!("{}/config/paths", url.trim_end_matches('/')))
            .send()
            .ok()?
            .error_for_status()
            .ok()?
            .json::<serde_json::Value>()
            .ok()?;
        response.get("daemon_jobs")?.as_str().map(str::to_owned)
    })() else {
        return checks::warning(
            CHECK,
            "Could not resolve the runner daemon's observation store".to_string(),
            None,
        );
    };

    let Some(recorded) = common::remote_line(client, &recorded_schema_command(&path))
        .and_then(|line| line.parse::<i64>().ok())
    else {
        return checks::warning(CHECK, format!("Could not read the schema recorded in {path}"),
            Some("Verify that the runner can read the store with sqlite3 or Python 3's sqlite3 module".to_string()));
    };
    let binary_schema = |command: &str| {
        common::remote_line(
            client,
            &format!(
                "{} --observation-schema-version",
                common::shell_word(command)
            ),
        )?
        .parse::<i64>()
        .ok()
    };
    // Read the running image, not its on-disk replacement after a binary swap.
    let daemon = session
        .remote_daemon_pid
        .and_then(|pid| binary_schema(&format!("/proc/{pid}/exe")));
    compare(
        runner_id,
        &path,
        recorded,
        daemon,
        binary_schema(homeboy_command),
    )
}

fn recorded_schema_command(path: &str) -> String {
    const SQL: &str = "SELECT MAX(version) FROM schema_migrations";
    // Python's stdlib is a fallback on hosts that have no sqlite3 CLI. Both
    // readers preserve WAL visibility without creating or migrating a store.
    const PYTHON: &str = "import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + '?mode=ro', uri=True); print(db.execute(sys.argv[2]).fetchone()[0])";
    let path = common::shell_word(path);
    let sql = common::shell_word(SQL);
    let python = common::shell_word(PYTHON);
    format!("if command -v sqlite3 >/dev/null 2>&1; then sqlite3 -readonly {path} {sql}; else python3 -c {python} {path} {sql}; fi")
}

fn compare(
    runner_id: &str,
    path: &str,
    recorded: i64,
    daemon: Option<i64>,
    command: Option<i64>,
) -> RunnerCheck {
    let mut details = BTreeMap::from([
        ("path".to_string(), path.to_string()),
        ("store_schema_version".to_string(), recorded.to_string()),
    ]);
    let mut mismatches = Vec::new();
    let mut unknown = Vec::new();
    for (name, version) in [("daemon", daemon), ("homeboy_path", command)] {
        match version {
            Some(version) => {
                details.insert(format!("{name}_schema_version"), version.to_string());
                if version != recorded {
                    mismatches.push(format!("{name} supports {version}"));
                }
            }
            None => unknown.push(name),
        }
    }
    let remediation = || {
        format!(
        "Run `homeboy runner refresh-homeboy {}` with a release that supports schema {recorded}, then rerun doctor.",
        posix_quote_arg(runner_id)
    )
    };
    if !mismatches.is_empty() {
        checks::error(
            CHECK,
            format!(
                "Runner observation store records schema {recorded}; {}",
                mismatches.join(", ")
            ),
            Some(remediation()),
            details,
        )
    } else if !unknown.is_empty() {
        checks::warning_with_details(
            CHECK,
            format!(
                "Could not query observation schema support from {}",
                unknown.join(", ")
            ),
            Some(remediation()),
            details,
        )
    } else {
        checks::ok_with_details(
            CHECK,
            format!("Runner daemon and homeboy_path support the recorded store schema {recorded}"),
            details,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::runner::doctor::RunnerDoctorStatus;

    #[test]
    fn either_binary_mismatching_the_store_fails_with_refresh_remediation() {
        for (daemon, command, mismatch) in [(32, 33, "daemon"), (33, 34, "homeboy_path")] {
            let check = compare(
                "lab",
                "/state/homeboy-v32.sqlite",
                33,
                Some(daemon),
                Some(command),
            );
            assert_eq!(check.status, RunnerDoctorStatus::Error);
            assert!(check.message.contains(mismatch));
            assert_eq!(check.details["store_schema_version"], "33");
            assert_eq!(check.details["daemon_schema_version"], daemon.to_string());
            assert_eq!(
                check.details["homeboy_path_schema_version"],
                command.to_string()
            );
            assert!(check
                .remediation
                .unwrap()
                .contains("homeboy runner refresh-homeboy"));
        }
        let matching = compare("lab", "/state/homeboy-v32.sqlite", 33, Some(33), Some(33));
        assert_eq!(matching.status, RunnerDoctorStatus::Ok);
    }
}
