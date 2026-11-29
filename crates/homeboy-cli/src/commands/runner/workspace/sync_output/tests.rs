use std::fs;

use clap::Parser;
use serde_json::json;

use super::super::{sync, RunnerWorkspaceSyncModeArg};
use super::project;
use crate::commands::runner::cli::RunnerCommand;
use crate::commands::runner::RunnerArgs;
use crate::commands::utils::response::map_cmd_result_to_json;
use homeboy::runner::{runners, RunnerValidationDependencySyncOutput};

#[derive(Parser)]
struct Invocation {
    #[command(flatten)]
    runner: RunnerArgs,
}

#[test]
fn workspace_sync_stdout_stays_bounded_and_preserves_full_opt_in() {
    homeboy::test_support::with_isolated_home(|_| {
        let root = tempfile::tempdir().unwrap();
        let runner_root = root.path().join("runner's workspace");
        let source = root.path().join("source");
        fs::create_dir(&runner_root).unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file.txt"), "source").unwrap();
        fs::write(source.join("copy.txt"), "source").unwrap();
        let runner = "sync-output-local";
        runners::create(
            &json!({"id": runner, "kind": "local", "workspace_root": runner_root}).to_string(),
            false,
        )
        .expect("create local runner");

        let (mut synced, exit_code) = sync(
            runner,
            source.display().to_string(),
            RunnerWorkspaceSyncModeArg::Snapshot,
            false,
        )
        .expect("sync local source");
        assert_eq!(exit_code, 0);
        let compact = serde_json::to_value(project(synced.clone(), false)).unwrap();
        // Check the CLI routes both views before inflating the result for the size contract.
        for full in [false, true] {
            let mut argv = vec![
                "homeboy",
                "workspace",
                "sync",
                runner,
                "--path",
                source.to_str().unwrap(),
            ];
            if full {
                argv.push("--full");
            }
            let invocation = Invocation::try_parse_from(argv).unwrap();
            let run = crate::commands::runner::run_command_output(invocation.runner);
            assert_eq!(run.exit_code, 0, "{:?}", run.stdout_result);
            let data = run.stdout_result.unwrap();
            assert_eq!(data["action"], "sync");
            assert_eq!(data.get("materialization_plan").is_some(), full);
            assert_eq!(data.get("next_command").is_some(), !full);
        }

        // Grow both inventories without doing thousands of extra filesystem transfers.
        for i in 0..2048 {
            synced.excludes.push(format!("generated/{i}/**"));
            synced
                .validation_dependencies
                .push(RunnerValidationDependencySyncOutput {
                    id: format!("dependency-{i}"),
                    role: "validation".into(),
                    local_path: format!("/local/dependency-{i}"),
                    remote_path: format!("/runner/dependency-{i}"),
                    prepare_cache: Some("hit".into()),
                });
        }
        let (data, _) = map_cmd_result_to_json(Ok((project(synced.clone(), false), exit_code)));
        let run = crate::commands::output_runtime::CommandRun::from_stdout_result(data, exit_code);
        let envelope = run.stdout_envelope();
        let data = envelope.data.as_ref().unwrap();
        assert_eq!(data, &compact);
        assert!(run.stdout_bytes().unwrap() < 4096);
        assert!(data.as_object().unwrap().len() <= 16);
        assert_eq!(data["action"], "sync");
        assert_eq!(data["runner_id"], runner);
        assert_eq!(data["sync_mode"], "snapshot");
        assert_eq!(data["snapshot_identity"], synced.snapshot_identity);
        assert!(data["source_dirty"].is_null());
        assert_eq!(data["files_transferred"], 1);
        assert_eq!(data["bytes_transferred"], 6);
        assert_eq!(data["remote_path"], synced.remote_path);
        assert_eq!(data["workspace_ref"], synced.workspace_ref);
        assert_eq!(
            data["prepared_workspace_lease"],
            synced.prepared_workspace_lease.as_ref().unwrap().as_str()
        );

        let next = data["next_command"].as_str().unwrap();
        assert!(envelope.summary.as_ref().unwrap().contains(next));
        let argv = shlex::split(next).expect("shell-ready next command");
        assert_eq!(&argv[1..3], ["runner", "exec"]);
        let invocation = Invocation::try_parse_from(
            std::iter::once("homeboy").chain(argv[2..].iter().map(String::as_str)),
        )
        .unwrap();
        let RunnerCommand::Exec(args) = invocation.runner.command else {
            panic!("expected runner exec");
        };
        assert_eq!(args.id, runner);
        assert_eq!(args.cwd.as_deref(), Some(synced.remote_path.as_str()));
        assert_eq!(args.command, ["pwd"]);

        let full = serde_json::to_value(project(synced, true)).unwrap();
        assert_eq!(full["action"], "sync");
        assert_eq!(full["files"], 2, "full view keeps the assembled file count");
        assert!(full["excludes"].as_array().unwrap().len() >= 2048);
        assert_eq!(
            full["validation_dependencies"].as_array().unwrap().len(),
            2048
        );
        for key in [
            "materialization_plan",
            "resource_lifecycle",
            "workspace_lease",
            "current_workspace",
        ] {
            assert!(full[key].is_object(), "missing full field {key}");
            assert!(data.get(key).is_none(), "leaked full field {key}");
        }
    });
}
