use super::types::RunnerCheck;
use super::{checks, common, RunnerSession, SshClient};
use homeboy::core::error::posix_quote_arg;
use std::collections::BTreeMap;
use std::time::Duration;

const CHECK: &str = "homeboy.store_schema";
/// One JSON row, so either SQLite reader below prints it as one line.
const RECORDED_SQL: &str = "SELECT json_object(
    'schema_version', (SELECT MAX(version) FROM schema_migrations),
    'data_version', (SELECT user_version FROM pragma_user_version),
    'triggers', (SELECT json_group_array(json_array(name, tbl_name))
                 FROM sqlite_master WHERE type = 'trigger'))";

#[derive(serde::Deserialize)]
struct Recorded {
    schema_version: i64,
    data_version: i64,
    /// Name and table of each trigger.
    triggers: Vec<(String, String)>,
}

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
        .and_then(|line| serde_json::from_str::<Recorded>(&line).ok())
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
    // Python's stdlib is a fallback on hosts that have no sqlite3 CLI. Both
    // readers preserve WAL visibility without creating or migrating a store.
    const PYTHON: &str = "import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).resolve().as_uri() + '?mode=ro', uri=True); print(db.execute(sys.argv[2]).fetchone()[0])";
    let path = common::shell_word(path);
    let sql = common::shell_word(RECORDED_SQL);
    let python = common::shell_word(PYTHON);
    format!("if command -v sqlite3 >/dev/null 2>&1; then sqlite3 -readonly {path} {sql}; else python3 -c {python} {path} {sql}; fi")
}

fn compare(
    runner_id: &str,
    path: &str,
    store: Recorded,
    daemon: Option<i64>,
    command: Option<i64>,
) -> RunnerCheck {
    let recorded = store.schema_version;
    let undeclared = homeboy::core::observation::store::undeclared_triggers(
        recorded,
        store.data_version,
        store.triggers,
    )
    .join(", ");
    let mut details = BTreeMap::from([
        ("path".to_string(), path.to_string()),
        ("store_schema_version".to_string(), recorded.to_string()),
    ]);
    if !undeclared.is_empty() {
        details.insert("undeclared_triggers".to_string(), undeclared.clone());
    }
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
    } else if !undeclared.is_empty() {
        checks::warning_with_details(
            CHECK,
            format!("Runner observation store has triggers this Homeboy does not declare: {undeclared}"),
            Some(format!(
                "Run `homeboy runner refresh-homeboy {}`; a current Homeboy drops them when it next opens the store.",
                posix_quote_arg(runner_id)
            )),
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

    fn recorded() -> Recorded {
        Recorded {
            schema_version: 33,
            data_version: 0,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn either_binary_mismatching_the_store_fails_with_refresh_remediation() {
        for (daemon, command, mismatch) in [(32, 33, "daemon"), (33, 34, "homeboy_path")] {
            let check = compare(
                "lab",
                "/state/homeboy-v32.sqlite",
                recorded(),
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
        let matching = compare(
            "lab",
            "/state/homeboy-v32.sqlite",
            recorded(),
            Some(33),
            Some(33),
        );
        assert_eq!(matching.status, RunnerDoctorStatus::Ok);
    }

    /// Reads a real store with the probe's own query (#21233).
    #[test]
    fn a_trigger_this_version_does_not_declare_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observations.sqlite");
        drop(homeboy::core::observation::ObservationStore::open_initialized_at(&path).unwrap());
        let db = rusqlite::Connection::open(&path).unwrap();
        let check = || {
            let line: String = db.query_row(RECORDED_SQL, [], |row| row.get(0)).unwrap();
            let store: Recorded = serde_json::from_str(&line).unwrap();
            let version = Some(store.schema_version);
            compare("lab", "/state/homeboy-v32.sqlite", store, version, version)
        };
        assert_eq!(check().status, RunnerDoctorStatus::Ok);

        db.execute_batch(
            "CREATE TRIGGER runs_metadata_cap_update BEFORE UPDATE ON runs BEGIN SELECT 1; END;",
        )
        .unwrap();
        let found = check();
        assert_eq!(found.status, RunnerDoctorStatus::Warning);
        assert!(found.message.ends_with(": runs_metadata_cap_update"));
        assert_eq!(
            found.details["undeclared_triggers"],
            "runs_metadata_cap_update"
        );
    }
}
