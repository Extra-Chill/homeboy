use clap::Parser;
use homeboy::core::config::ConfigEntity;
use homeboy::runner::runners::Runner;
use serde_json::{json, Value};

use super::super::cli::RunnerArgs;
use super::super::dispatch::{map_registry, run};
use super::super::types::{RunnerOutput, REDACTED_ENV_VALUE};
use super::runner_with_env;

#[derive(Parser)]
struct RunnerInvocation {
    #[command(flatten)]
    args: RunnerArgs,
}

fn invoke(args: &[&str]) -> Value {
    let args =
        RunnerInvocation::try_parse_from(std::iter::once("runner").chain(args.iter().copied()))
            .expect("parse runner command");
    let (output, exit_code) = run(args.args).expect("run runner command");
    assert_eq!(exit_code, 0);
    serde_json::to_value(output).expect("serialize output")
}

#[test]
fn runner_env_shows_public_baseline_and_sources_without_resolving_secrets() {
    homeboy::test_support::with_isolated_home(|_| {
        let config = homeboy::core::paths::homeboy().expect("config root");
        let path = Runner::config_path_in_root(&config, "fixture");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Write an old config directly: current config writes reject PI_API_KEY.
        std::fs::write(
            path,
            json!({
                "kind": "local",
                "homeboy_path": "/selected/bin/homeboy",
                "env": {
                    "PATH": "/configured/bin",
                    "HOMEBOY_COMMAND": "/pinned/bin/homeboy",
                    "JOB_MODE": "preview",
                    "PI_API_KEY": "legacy-secret-value",
                    "OPAQUE": "declared-secret-value",
                    "RUNTIME_VALUE": "runtime-secret-value",
                    "HOMEBOY_AGENT_RUNTIME_SECRET_ENV": "RUNTIME_VALUE",
                    "SERVICE_URL": "https://example.test/?token=embedded-secret-value"
                },
                "secret_env": {
                    "OPAQUE": { "env": "UNSET_FIXTURE_SECRET" },
                    "FILE_VALUE": { "file": "/nonexistent/homeboy-secret" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let output = invoke(&["env", "fixture"]);
        assert_eq!(output["env"]["JOB_MODE"], "preview");
        assert_eq!(output["env_sources"]["JOB_MODE"], json!(["runner.env"]));
        assert_eq!(output["env"]["PATH"], "/selected/bin:/configured/bin");
        assert_eq!(
            output["env_sources"]["PATH"],
            json!(["runner.env", "runner.homeboy_path"])
        );
        assert_eq!(output["env"]["HOMEBOY_COMMAND"], "/pinned/bin/homeboy");
        assert_eq!(
            output["env_sources"]["HOMEBOY_COMMAND"],
            json!(["runner.env"])
        );
        for key in ["PI_API_KEY", "OPAQUE", "RUNTIME_VALUE"] {
            assert_eq!(output["env"][key], REDACTED_ENV_VALUE);
        }
        assert_eq!(
            output["secret_env"]["OPAQUE"]["env"],
            "UNSET_FIXTURE_SECRET"
        );
        assert_eq!(
            output["secret_env"]["FILE_VALUE"]["file"],
            "/nonexistent/homeboy-secret"
        );
        assert_eq!(output["values_redacted"], true);
        assert!(!output.to_string().contains("-secret-value"));

        let targeted = invoke(&["env", "fixture", "--key", "JOB_MODE", "--key", "FILE_VALUE"]);
        assert_eq!(targeted["env"], json!({ "JOB_MODE": "preview" }));
        assert_eq!(
            targeted["env_sources"],
            json!({ "JOB_MODE": ["runner.env"] })
        );
        assert_eq!(targeted["secret_env"].as_object().unwrap().len(), 1);
        assert_eq!(
            targeted["secret_env"]["FILE_VALUE"]["values_redacted"],
            true
        );

        let show = invoke(&["show", "fixture"]);
        assert_eq!(show["environment_command"], "homeboy runner env fixture");
        assert_eq!(show["entity"]["homeboy_path"], "/selected/bin/homeboy");
        assert!(show.pointer("/entity/env").is_none());
        assert!(show.pointer("/entity/secret_env").is_none());
    });
}

#[test]
fn runner_env_keeps_remote_path_defaults_on_the_runner() {
    homeboy::test_support::with_isolated_home(|_| {
        homeboy::core::server::create(
            r#"{
                "id": "fixture-ssh",
                "host": "runner.example.test",
                "user": "fixture",
                "env": {"SHELL_MODE": "login"},
                "runner": {
                    "workspace_root": "/srv/workspace",
                    "homeboy_path": "/srv/bin/homeboy",
                    "env": {"JOB_MODE": "preview"}
                }
            }"#,
            false,
        )
        .expect("create SSH runner configuration");

        let output = invoke(&["env", "fixture-ssh"]);
        assert_eq!(
            output["env"],
            json!({"JOB_MODE": "preview", "HOMEBOY_COMMAND": "/srv/bin/homeboy"})
        );
        assert_eq!(
            output["env_sources"]["HOMEBOY_COMMAND"],
            json!(["runner.homeboy_path"])
        );
        assert_eq!(output["values_redacted"], false);
    });
}

#[test]
fn registry_list_output_redacts_runner_env_values() {
    let list = RunnerOutput {
        command: "runner.list".to_string(),
        entities: Some(vec![runner_with_env("lab")]),
        ..Default::default()
    };
    let (output, exit_code) = map_registry(Ok((list, 0))).expect("map output");
    assert_eq!(exit_code, 0);
    let value = serde_json::to_value(output).expect("serialize output");
    let env = value.pointer("/entities/0/env").expect("runner env");
    assert_eq!(env["PI_API_KEY"], REDACTED_ENV_VALUE);
    assert_eq!(
        env["HOMEBOY_PUBLIC_ARTIFACT_BASE_URL"],
        "https://artifacts.example.test"
    );
    assert!(!value.to_string().contains("secret-token"));
}
