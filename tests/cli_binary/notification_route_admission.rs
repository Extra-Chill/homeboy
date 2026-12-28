use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
#[test]
fn cook_preview_reports_default_resolver_match_and_missing_context() {
    let home = tempfile::tempdir().expect("home");
    let sentinel = home.path().join("resolver-invoked");
    install_default_notification_resolver(home.path(), &sentinel);
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    super::cook_preview_lifecycle::initialize_git_repository(repository.path());

    for placement in ["local", "lab"] {
        let args = [
            "--placement",
            placement,
            "agent-task",
            "cook",
            "--preview",
            "--repo",
            repository.path().to_str().unwrap(),
            "--task-url",
            "https://github.com/Extra-Chill/homeboy/issues/20034",
            "--head",
            "fix/notification-preview",
            "--base",
            "main",
            "--goal",
            "Verify notification route resolution",
            "--verify",
            "cargo test -p homeboy-cli",
        ];
        for has_context in [true, false] {
            let mut preview = command(&home, &args);
            let output_path = home.path().join("preview.json");
            preview
                .current_dir(repository.path())
                .env("PATH", &path)
                .arg("--output")
                .arg(&output_path);
            if !has_context {
                preview.env_remove("HOMEBOY_SESSION_THREAD_ID");
            }
            let output = preview.output().expect("run Cook preview");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                sentinel.exists(),
                "{placement}: resolver did not run: {stderr}"
            );
            fs::remove_file(&sentinel).expect("clear resolver sentinel");
            let result: serde_json::Value =
                serde_json::from_slice(&fs::read(&output_path).expect("Cook preview output"))
                    .expect("Cook preview JSON");
            assert!(output.status.success(), "{result}\n{stderr}");
            let resolved = &result["data"]["resolved"];
            assert_eq!(resolved["placement"]["selected"], placement, "{result}");
            let resolution = &resolved["notification_resolution"];
            assert_eq!(resolution["resolver_transport"], "test.completed");
            assert_eq!(
                resolution["classification"],
                if has_context {
                    "resolver"
                } else {
                    "route_less"
                }
            );
            if placement == "lab" {
                // No runner is configured: the Cook queues for Lab admission,
                // and its gates are not probed on the controller.
                assert_eq!(resolved["placement"]["admission"]["state"], "indeterminate");
                assert_eq!(resolved["gates"]["preflight"]["status"], "deferred");
            }
            if has_context {
                assert!(!stderr.contains("route is route-less"), "{stderr}");
            } else {
                assert!(
                    stderr.contains("resolver transport `test.completed` was consulted"),
                    "{stderr}"
                );
                assert!(
                    stderr.contains("caller context missing: HOMEBOY_SESSION_THREAD_ID"),
                    "{stderr}"
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn cook_startup_persists_the_route_resolved_from_caller_context() {
    let home = tempfile::tempdir().expect("home");
    let sentinel = home.path().join("resolver-invoked");
    install_default_notification_resolver(home.path(), &sentinel);
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    super::cook_preview_lifecycle::initialize_git_repository(repository.path());
    let run_id = "agent-task-notification-route-fixture";
    let _submitted = super::submitted_cook::SubmittedCook {
        cook_id: run_id,
        scope: ("--repo", repository.path()),
        command: || {
            let mut command = command(&home, &[]);
            command.env("PATH", &path);
            command
        },
    };
    let output = command(
        &home,
        &[
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            run_id,
            "--repo",
            repository.path().to_str().unwrap(),
            "--head",
            "fix/notification-route",
            "--base",
            "main",
            "--prompt",
            "Verify notification route binding",
            "--no-finalize",
        ],
    )
    .current_dir(repository.path())
    .env("PATH", &path)
    .output()
    .expect("run Cook admission");
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(sentinel.exists(), "resolver did not run: {stderr}");
    assert!(!stderr.contains("route is route-less"), "{stderr}");
    let store = homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
        home.path().join(".local/share/homeboy"),
    );
    let record = store.read_record_bounded(run_id).expect("admitted Cook");
    assert_eq!(
        record.metadata()["notification_route"]["transport"],
        "test.completed"
    );
    assert_eq!(
        record.metadata()["notification_route"]["route"],
        "discord:v1:thread:42"
    );
}

#[cfg(unix)]
#[test]
fn cook_batch_resolves_the_default_route_in_preview_and_execution() {
    let home = tempfile::tempdir().expect("temporary home");
    let sentinel = home.path().join("resolver-invoked");
    install_default_notification_resolver(home.path(), &sentinel);

    let output = command(
        &home,
        &[
            "agent-task",
            "fanout",
            "cook-batch",
            "--run-plan",
            "--repo",
            "fixture",
            "https://github.com/Extra-Chill/homeboy/issues/14195",
        ],
    )
    .output()
    .expect("run cook-batch");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        sentinel.exists(),
        "cook-batch must resolve the default route: {stderr}"
    );
    assert!(!stderr.contains("route is route-less"), "{stderr}");
    assert_batch_requires_gate(&output);

    fs::remove_file(&sentinel).expect("clear resolver sentinel");
    let output = command(
        &home,
        &[
            "--notification-transport",
            "test.completed",
            "--notification-route",
            "opaque-explicit-route",
            "agent-task",
            "fanout",
            "cook-batch",
            "--repo",
            "fixture",
            "https://github.com/Extra-Chill/homeboy/issues/14195",
        ],
    )
    .output()
    .expect("run explicit cook-batch");
    assert_batch_requires_gate(&output);
    assert!(
        !sentinel.exists(),
        "an explicit route must take precedence over ambient resolution"
    );

    let output = command(
        &home,
        &[
            "agent-task",
            "fanout",
            "cook-batch",
            "--repo",
            "fixture",
            "https://github.com/Extra-Chill/homeboy/issues/14195",
        ],
    )
    .env("HOMEBOY_NOTIFICATION_TRANSPORT", "propagated.completed")
    .env("HOMEBOY_NOTIFICATION_ROUTE", "opaque-propagated-route")
    .output()
    .expect("run propagated cook-batch");
    assert_batch_requires_gate(&output);
    assert!(
        !sentinel.exists(),
        "a propagated route must take precedence over ambient resolution"
    );

    for args in [
        &[
            "agent-task",
            "fanout",
            "cook-batch",
            "--repo",
            "fixture",
            "https://github.com/Extra-Chill/homeboy/issues/14195",
        ][..],
        &[
            "agent-task",
            "fanout",
            "cook-batch",
            "--repo",
            "fixture",
            "--preview",
            "https://github.com/Extra-Chill/homeboy/issues/14195",
        ][..],
    ] {
        let output = command(&home, args).output().expect("run preview");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            sentinel.exists(),
            "preview must resolve before execution: {stderr}"
        );
        assert!(!stderr.contains("route is route-less"), "{stderr}");
        assert_batch_requires_gate(&output);
        fs::remove_file(&sentinel).expect("clear resolver sentinel");
    }
}

#[cfg(unix)]
fn assert_batch_requires_gate(output: &std::process::Output) {
    assert!(!output.status.success());
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cook-batch diagnostics");
    assert_eq!(
        result["diagnostics"]["details"]["field"], "verify",
        "{result}"
    );
}

#[cfg(unix)]
fn install_default_notification_resolver(home: &Path, sentinel: &Path) {
    let extension = home.join(".config/homeboy/extensions/resolver-test");
    fs::create_dir_all(&extension).expect("extension directory");
    fs::write(
        home.join(".config/homeboy/homeboy.json"),
        r#"{"notifications":{"default_transport":"test.completed"}}"#,
    )
    .expect("configure default transport");
    let resolver = format!(
        r#"cat >/dev/null; touch '{}';
if [ -n "$HOMEBOY_SESSION_THREAD_ID" ]; then
  printf '{{"schema":"homeboy/notification-route-resolver/v1","status":"matched","route":"discord:v1:thread:%s"}}' "$HOMEBOY_SESSION_THREAD_ID"
else
  printf '%s' '{{"schema":"homeboy/notification-route-resolver/v1","status":"unmatched","missing_context":["HOMEBOY_SESSION_THREAD_ID"]}}'
fi"#,
        sentinel.display()
    );
    fs::write(
        extension.join("resolver-test.json"),
        serde_json::json!({
            "name": "Notification resolver fixture",
            "version": "0.0.0",
            "notification_transports": [{
                "id": "test.completed",
                "command": homeboy_core::test_support::confirming_transport_command(),
                "route_resolver": { "command": ["sh", "-c", resolver] }
            }, {
                "id": "other.completed",
                "command": homeboy_core::test_support::confirming_transport_command(),
                "route_resolver": { "command": ["sh", "-c", "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"matched\",\"route\":\"other-route\"}'"] }
            }]
        })
        .to_string(),
    )
    .expect("extension manifest");
}

#[cfg(unix)]
fn command(home: &tempfile::TempDir, args: &[&str]) -> Command {
    let mut command = Command::new(homeboy_bin());
    command
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("HOMEBOY_SESSION_THREAD_ID", "42")
        .env("HOMEBOY_NO_UPDATE_CHECK", "1");
    command
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
