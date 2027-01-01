use std::path::Path;
use std::process::{Command, Stdio};

use homeboy::core::{Error, Result};
use homeboy_engine_primitives::{
    command,
    test_execution::{suite_timeout_from_env, REVIEW_TEST_TIMEOUT_PREFIX, SUITE_TIMEOUT_ENV},
};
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
        args.changed.resolve()?.map(|changes| changes.all_paths()),
        !configured,
    )?;
    Ok(select_plan(plan, configured, args.preview || args.preflight_only).map(|plan| (root, plan)))
}

/// Decide whether a projected workflow plan replaces the native test runner.
/// A plan that selected no runnable commands must not shadow a component's
/// native test support: that would turn "nothing ran" into a passing gate.
/// Preview and preflight-only keep the plan so its skip reasons stay visible.
fn select_plan(
    plan: Option<WorkflowPlan>,
    native_supported: bool,
    inspect_only: bool,
) -> Option<WorkflowPlan> {
    plan.filter(|plan| inspect_only || !native_supported || !plan.commands.is_empty())
}

pub(crate) fn run(root: &Path, plan: WorkflowPlan) -> CmdResult<Value> {
    use homeboy_core::observation::{ActiveObservation, NewRunRecordBuilder, RunStatus};
    use homeboy_engine_primitives::phase_timing::PhaseTimer;

    let observation = ActiveObservation::start_best_effort(
        NewRunRecordBuilder::new("test")
            .command("homeboy review test")
            .cwd_path(root)
            .current_homeboy_version()
            .build(),
    );
    let result = PhaseTimer::current().time_with_outcome(
        "workflow_test.execute",
        || run_plan(root, plan),
        |(_, code)| *code != 0,
    );
    if let Some(observation) = observation {
        let status = match &result {
            Ok((_, 0)) => RunStatus::Pass,
            Ok(_) => RunStatus::Fail,
            Err(_) => RunStatus::Error,
        };
        observation.finish(status, None);
    }
    result
}

fn run_plan(root: &Path, plan: WorkflowPlan) -> CmdResult<Value> {
    // Zero executed commands is never a pass: report why instead.
    if plan.commands.is_empty() {
        return Ok((
            json!({
                "status": "no_tests_executed",
                "reason": "the workflow projection selected no runnable commands and the component has no native test runner; see plan.skipped",
                "plan": plan,
                "results": [],
            }),
            1,
        ));
    }
    let mut results = Vec::new();
    let mut exit_status = 0;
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
                    exit_status = exit_status.max(if exit_code == 124 { 124 } else { 1 });
                    failed_job = Some(job);
                }
            }
            Err(error) => {
                results.push(json!({ "source": gate.source, "status": "failed", "error": error.to_string() }));
                exit_status = exit_status.max(1);
                failed_job = Some(job);
            }
        }
    }
    let status = if exit_status != 0 { "failed" } else { "passed" };
    Ok((
        json!({ "status": status, "plan": plan, "results": results }),
        exit_status,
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
        .get(SUITE_TIMEOUT_ENV)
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
        eprintln!(
            "{REVIEW_TEST_TIMEOUT_PREFIX}workflow test command timed out after {}s",
            timeout.as_secs()
        );
        return Ok(124);
    }
    Ok(output.output.status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_review::github_workflow::{WorkflowSkip, WorkflowSource};
    use std::collections::BTreeMap;

    fn source() -> WorkflowSource {
        WorkflowSource {
            workflow: ".github/workflows/homeboy.yml".into(),
            job: Some("test".into()),
            step: Some(0),
        }
    }

    fn plan(commands: Vec<WorkflowCommand>) -> WorkflowPlan {
        WorkflowPlan {
            base_ref: "origin/main".into(),
            changed_files: vec![],
            commands,
            skipped: vec![WorkflowSkip {
                source: source(),
                reason: "PR branch filters require GitHub event context".into(),
            }],
        }
    }

    fn shell(run: &str) -> WorkflowCommand {
        WorkflowCommand {
            source: source(),
            working_directory: ".".into(),
            env: BTreeMap::new(),
            command: Gate::Shell {
                run: run.into(),
                shell: "bash".into(),
            },
        }
    }

    #[test]
    fn empty_plan_with_native_support_falls_through_to_native_runner() {
        assert!(select_plan(Some(plan(vec![])), true, false).is_none());
        // Preview/preflight still surface the plan and its skip reasons.
        assert!(select_plan(Some(plan(vec![])), true, true).is_some());
        // A plan with runnable commands still replaces the native runner.
        assert!(select_plan(Some(plan(vec![shell("true")])), true, false).is_some());
    }

    #[test]
    fn empty_plan_without_native_support_fails_with_no_tests_executed() {
        let plan = select_plan(Some(plan(vec![])), false, false).expect("plan kept");
        let dir = tempfile::tempdir().unwrap();
        let (value, code) = run(dir.path(), plan).unwrap();
        assert_ne!(code, 0);
        assert_eq!(value["status"], "no_tests_executed");
        assert_eq!(value["results"].as_array().unwrap().len(), 0);
        assert_eq!(value["plan"]["skipped"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn plan_whose_commands_all_pass_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (value, code) = run(&root, plan(vec![shell("true"), shell("exit 0")])).unwrap();
        assert_eq!(code, 0);
        assert_eq!(value["status"], "passed");
        assert_eq!(value["results"].as_array().unwrap().len(), 2);
    }
}
