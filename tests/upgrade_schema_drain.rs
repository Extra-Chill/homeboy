#![cfg(unix)]

use homeboy_core::api_jobs::{JobStatus, JobStore};
use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[test]
fn schema_refusal_names_live_job_and_drain_preserves_queue() {
    with_isolated_home(|home| {
        let prefix = home.path().join("bin");
        std::fs::create_dir(&prefix).unwrap();
        let binary = prefix.join("homeboy");
        std::fs::copy(env!("CARGO_BIN_EXE_homeboy"), &binary).unwrap();
        let _path = EnvVarGuard::set(
            "PATH",
            format!("{}:{}", prefix.display(), std::env::var("PATH").unwrap()),
        );
        let workspace = home.path().join("source");
        std::fs::create_dir(&workspace).unwrap();
        let identity = homeboy_core::build_identity::current();
        std::fs::write(
            workspace.join("Cargo.toml"),
            format!(
                "[package]\nname = \"homeboy\"\nversion = \"{}\"\n",
                identity.version
            ),
        )
        .unwrap();
        std::fs::write(workspace.join("homeboy.json"), r#"{"id":"homeboy"}"#).unwrap();
        // The staged artifact advertises the next schema. Delegate all other
        // commands, including daemon startup, to the real fixture binary.
        let candidate = workspace.join("candidate");
        std::fs::write(&candidate, format!(
            "#!/bin/sh\nif [ \"$1\" = --observation-schema-version ]; then echo {}; else exec {} \"$@\"; fi\n",
            homeboy_core::observation::store::CURRENT_SCHEMA_VERSION + 1,
            homeboy_core::error::posix_quote_arg(env!("CARGO_BIN_EXE_homeboy")),
        )).unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = homeboy_core::defaults::HomeboyConfig::default();
        config.defaults.install_methods.source.upgrade_command =
            "mkdir -p \"$CARGO_TARGET_DIR/release\" && cp candidate \"$CARGO_TARGET_DIR/release/homeboy\"".into();
        homeboy_core::defaults::save_config(&config).unwrap();

        let call = |args: &[&str]| Command::new(&binary).args(args).output().unwrap();
        let data = |output: Output| {
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            payload(&output)
        };
        data(call(&["daemon", "ensure-running"]));
        let original_lease = homeboy_core::daemon::read_status()
            .unwrap()
            .freshness
            .lease_id;
        assert!(original_lease.is_some());
        let definition = workspace.join("workflow.json");
        let release = home.path().join("release-job");
        std::fs::write(&definition, json!({
            "schema": "homeboy/workflow/v1", "id": "schema-drain",
            "steps": [{"id": "hold", "exec": {"program": "sh", "args": ["-c", "while [ ! -f \"$1\" ]; do sleep 0.1; done", "sh", release]}}]
        }).to_string()).unwrap();
        let workflow = || ["workflow", "run", definition.to_str().unwrap()];
        let running = data(call(&workflow()));
        let running_id = running["job"]["job_id"].as_str().unwrap().parse().unwrap();
        let db = homeboy_core::paths::observation_db().unwrap();
        let store_job = |id| {
            JobStore::open_without_reconciliation(&db)
                .unwrap()
                .get(id)
                .unwrap()
        };
        wait_for(|| store_job(running_id).status == JobStatus::Running);

        let upgrade = [
            "upgrade",
            "--force",
            "--method",
            "source",
            "--source-path",
            workspace.to_str().unwrap(),
            "--skip-extensions",
            "--no-restart-services",
        ];
        let refused = call(&upgrade);
        assert!(!refused.status.success());
        let failure = payload(&refused);
        assert_eq!(
            failure["failure"]["predicate"], "schema_change",
            "{failure}"
        );
        let blocker = failure["failure"]["live_work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|work| work["id"] == running_id.to_string())
            .unwrap();
        assert_eq!(blocker["operation"], "controller.workflow");
        assert_eq!(
            blocker["inspect_command"],
            format!("homeboy daemon jobs show {running_id}")
        );
        let status = data(call(&[
            "self",
            "status",
            failure["operation_id"].as_str().unwrap(),
        ]));
        assert_eq!(status["failure"], failure["failure"]);

        let child = Command::new(&binary)
            .args(upgrade)
            .args(["--drain", "--drain-timeout", "30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(|| data(call(&["self", "status"]))["upgrade"]["phase"] == "draining_schema_work");
        let queued = data(call(&[&workflow()[..], &["--instance", "queued"]].concat()));
        let queued_id = queued["job"]["job_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(store_job(queued_id).status, JobStatus::Queued);
        assert_eq!(store_job(running_id).status, JobStatus::Running);
        std::fs::write(release, "").unwrap();
        let drained = child.wait_with_output().unwrap();
        assert!(
            String::from_utf8_lossy(&drained.stderr).contains("draining observation schema work")
        );
        let installed = data(drained);
        let new_lease = homeboy_core::daemon::read_status()
            .unwrap()
            .freshness
            .lease_id;
        assert!(new_lease.is_some());
        assert_ne!(new_lease, original_lease);
        assert_eq!(installed["upgraded"], true);
        assert_eq!(
            std::fs::read(&binary).unwrap(),
            std::fs::read(candidate).unwrap()
        );
        assert_eq!(store_job(running_id).status, JobStatus::Succeeded);
        wait_for(|| store_job(queued_id).status == JobStatus::Succeeded);
        data(call(&["daemon", "stop"]));
    });
}

fn payload(output: &Output) -> Value {
    serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })["data"]
        .clone()
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "fixture did not reach the expected state"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
