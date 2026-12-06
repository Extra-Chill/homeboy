use std::path::Path;
use std::process::{Command, Stdio};

use homeboy::core::{Error, Result};
use homeboy_engine_primitives::{command, test_execution::suite_timeout_from_env};
use homeboy_extension_contract::ExtensionCapability;
use homeboy_review::github_workflow::{self, Command as Gate, WorkflowCommand, WorkflowPlan};
use serde_json::{json, Value};

use crate::commands::{source_command::resolve_source_context, test::TestArgs, CmdResult};

const WORKFLOW_CHILD: &str = "HOMEBOY_REVIEW_WORKFLOW_CHILD";

pub(crate) fn resolve(args: &TestArgs) -> Result<Option<(std::path::PathBuf, WorkflowPlan)>> {
    // An explicit test invocation (including an invocation dispatched by CI)
    // must go straight to the native runner, not rediscover its own workflow.
    if std::env::var_os(WORKFLOW_CHILD).is_some()
        || (!args.preview && std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true"))
        || args.release_readiness_source.is_some()
        || !args.extension_override.extensions.is_empty()
        || args.skip_lint
        || args.coverage
        || args.coverage_min.is_some()
        || args.analyze
        || args.ci_job.is_some()
        || args.differential
        || args.setting_args.has_overrides()
        || args.baseline_args.baseline
        || args.baseline_args.ignore_baseline
        || args.baseline_args.ratchet
        || !args.args.is_empty()
    {
        return Ok(None);
    }
    let source = resolve_source_context(
        &args.comp,
        &args.setting_args,
        &args.extension_override,
        None,
    )?;
    let Some(root) = source.git_root else {
        return Ok(None);
    };
    let configured = source.component.has_script(ExtensionCapability::Test)
        || homeboy::core::extension::resolve::has_linked_extension_for_capability(
            &source.component,
            ExtensionCapability::Test,
        )?;
    let plan = github_workflow::plan(
        &root,
        &source.component_id,
        args.changed.changed_since(),
        args.changed.resolve()?,
        !configured,
    )?;
    Ok(plan.map(|plan| (root, plan)))
}

pub(crate) fn run(root: &Path, plan: WorkflowPlan) -> CmdResult<Value> {
    let mut results = Vec::new();
    let mut failed = false;
    let mut failed_job = None;
    for gate in &plan.commands {
        let job = (&gate.source.workflow, &gate.source.job);
        if failed_job.as_ref() == Some(&job) {
            results.push(json!({ "source": gate.source, "status": "skipped", "reason": "an earlier command in this job failed" }));
            continue;
        }
        eprintln!(
            "Running {} / {}",
            gate.source.workflow,
            gate.source.job.as_deref().unwrap_or("<unknown job>")
        );
        match run_gate(root, gate) {
            Ok(exit_code) => {
                let status = if exit_code == 0 { "passed" } else { "failed" };
                results.push(
                    json!({ "source": gate.source, "status": status, "exit_code": exit_code }),
                );
                if exit_code != 0 {
                    failed = true;
                    failed_job = Some(job);
                }
            }
            Err(error) => {
                results.push(json!({ "source": gate.source, "status": "failed", "error": error.to_string() }));
                failed = true;
                failed_job = Some(job);
            }
        }
    }
    Ok((
        json!({ "plan": plan, "results": results }),
        i32::from(failed),
    ))
}

fn run_gate(root: &Path, gate: &WorkflowCommand) -> Result<i32> {
    let mut command = match &gate.command {
        Gate::Shell { run, shell } => {
            let mut command = match shell.as_str() {
                "sh" => Command::new("sh"),
                _ => Command::new("bash"),
            };
            if shell == "bash" {
                command.args(["--noprofile", "--norc", "-eo", "pipefail"]);
            } else {
                command.arg("-e");
            }
            command.args(["-c", run]);
            command
        }
        Gate::Homeboy { argv } => {
            let binary = std::env::current_exe().map_err(|err| Error::from_io_error(&err, None))?;
            let mut command = Command::new(binary);
            command.args(["--placement", "local"]).args(argv);
            command
        }
    };
    let directory = root.join(&gate.working_directory);
    let directory = directory
        .canonicalize()
        .map_err(|err| Error::from_io_error(&err, Some(directory.display().to_string())))?;
    if !directory.starts_with(root) {
        return Err(Error::validation_invalid_argument(
            "working-directory",
            "workflow working directory resolves outside the checkout",
            None,
            None,
        ));
    }
    command.current_dir(directory);
    command.envs(&gate.env).env(WORKFLOW_CHILD, "1");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let timeout = gate
        .env
        .get("HOMEBOY_TEST_TIMEOUT_SECONDS")
        .and_then(|seconds| seconds.parse().ok())
        .filter(|&seconds| seconds > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or_else(|| suite_timeout_from_env().suite_timeout());
    let mut owner = command::ExecutionOwner::spawn(&mut command)
        .map_err(|err| Error::from_io_error(&err, Some("start workflow gate".into())))?;
    let output = command::wait_with_bounded_output_supervised_owned(
        &mut owner,
        64 * 1024,
        timeout,
        std::time::Duration::from_secs(30),
        || false,
        |_, _| Ok(()),
    )
    .map_err(|err| Error::from_io_error(&err, Some("wait for workflow gate".into())))?;
    eprint!(
        "{}{}",
        String::from_utf8_lossy(&output.output.stdout),
        String::from_utf8_lossy(&output.output.stderr)
    );
    if output.termination != command::SupervisedCommandTermination::Completed {
        return Ok(124);
    }
    Ok(output.output.status.code().unwrap_or(1))
}
