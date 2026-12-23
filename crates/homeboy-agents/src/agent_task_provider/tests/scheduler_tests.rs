use super::super::test_pi::FakePi;
use super::common::{request, script};
use super::*;
use crate::agent_task::AgentTaskArtifactDeclaration;
use crate::agent_task::WorkspaceEvidence;
use homeboy_lifecycle_contract::RunExecutionState;

use crate::agent_task_scheduler::{
    AgentTaskExecutionBudget, AgentTaskProviderRotationEntry, AgentTaskProviderRotationPolicy,
};
use std::sync::{Arc, Mutex};

// Node is only fixture logic here: FakePi still handles the real CLI probes
// and inference emits Pi events, never the retired executor response protocol.
fn node_pi(body: &str) -> FakePi {
    let prelude = r#"
const fs = require('fs'), path = require('path');
const config = JSON.parse(process.env.HOMEBOY_AGENT_TASK_EXECUTOR_CONFIG_JSON);
const launch = JSON.parse(process.env.HOMEBOY_AGENT_TASK_PROVIDER_LAUNCH_CONTEXT_JSON);
const args = process.argv.slice(1);
const artifacts = path.dirname(args[args.indexOf('--session') + 1]);
function answer(text) { console.log(JSON.stringify({type:'message_end',message:{role:'assistant',stopReason:'stop',content:[{type:'text',text}]}})); }
function failure(text) { console.log(JSON.stringify({type:'message_end',message:{role:'assistant',stopReason:'error',errorMessage:text}})); }
"#;
    FakePi::new(&format!(
        // `exec` keeps node as the provider process itself, as the real `pi`
        // is, rather than a descendant whose idle timer wakeups would read as
        // descendant activity to the liveness watchdog.
        "exec node -e {} -- \"$@\"",
        shell_quote(&format!("{prelude}\n{body}"))
    ))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

static DEFAULT_TIMEOUT_ENV_LOCK: Mutex<()> = Mutex::new(());

use homeboy_test_support::git::run as git;

fn linked_cook_source(temp: &tempfile::TempDir) -> std::path::PathBuf {
    let repository = temp.path().join("repository");
    let source = temp.path().join("source");
    std::fs::create_dir(&repository).expect("create repository");
    git(&repository, &["init", "--quiet", "-b", "main"]);
    git(&repository, &["config", "user.email", "test@example.com"]);
    git(&repository, &["config", "user.name", "Homeboy Test"]);
    std::fs::write(repository.join("base.txt"), "base\n").expect("write base");
    git(&repository, &["add", "base.txt"]);
    git(&repository, &["commit", "--quiet", "-m", "base"]);
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--detach",
            source.to_str().expect("source path"),
            "HEAD",
        ],
    );
    source
}

fn remapped_cook_source(temp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let controller = linked_cook_source(temp);
    let runner = temp.path().join("runner-snapshot");
    git(
        &controller,
        &[
            "clone",
            "--quiet",
            controller.to_str().expect("controller path"),
            runner.to_str().expect("runner path"),
        ],
    );
    (controller, runner)
}

#[test]
fn remapped_lab_cook_spawns_and_harvests_from_runner_snapshot_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (controller, source) = remapped_cook_source(&temp);
    let marker = temp.path().join("provider-started");
    let base = String::from_utf8(
        homeboy_test_support::git::GitFixture::new(&source)
            .execute(&["rev-parse", "HEAD"])
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let fake = node_pi(&format!("let cp=require('child_process');if(cp.execFileSync('git',['rev-parse','origin/trunk']).toString().trim()!=={base:?})throw Error('wrong base');cp.execFileSync('git',['diff','origin/trunk','--stat']);fs.writeFileSync('provider-change.txt','changed\\n');cp.execFileSync('git',['add','provider-change.txt']);cp.execFileSync('git',['-c','user.name=Homeboy','-c','user.email=homeboy@example.test','commit','-m','provider change'],{{stdio:'ignore'}});const home=process.env.HOME; const files=cp.execFileSync('/bin/sh',['-c','ls -A ~/']).toString().trim().split('\\n').filter(Boolean);fs.writeFileSync({:?},JSON.stringify({{cwd:process.cwd(),workspace:launch.execution_cwd,home,tmp:process.env.TMPDIR,files}}));answer('provider spawned');",marker));
    let mut request = fake.request("cook-provider");
    let provider = fake.provider();
    request.workspace.root = Some(source.display().to_string());
    request.metadata = serde_json::json!({
        "cook_workspace_identity": crate::agent_task_workspace_identity::attest_workspace(&controller)
            .expect("attest source"),
    });
    WorkspaceEvidence::BaseSnapshot.set(
        &mut request.metadata,
        json!({
            "schema": "homeboy/cook-workspace-base-snapshot/v1",
            "base": "trunk", "resolved_base": base, "destination_head": base
        }),
    );
    let mut plan = AgentTaskPlan::new("remapped-lab-cook-provider", vec![request]);
    crate::agent_task_service::bind_runner_snapshot_workspace_attestations(&mut plan)
        .expect("bind runner snapshot");

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .run(plan);

    assert_eq!(aggregate.totals.succeeded, 1, "{aggregate:?}");
    let provider_observation: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).expect("provider marker"))
            .expect("provider observation");
    let provider_cwd = provider_observation["cwd"].as_str().expect("provider cwd");
    assert_ne!(
        provider_cwd,
        std::fs::canonicalize(&source)
            .expect("canonical source")
            .display()
            .to_string(),
        "provider must run in the isolated attempt workspace"
    );
    assert_eq!(provider_observation["workspace"], provider_cwd);
    let home = Path::new(provider_observation["home"].as_str().unwrap());
    let tmp = Path::new(provider_observation["tmp"].as_str().unwrap());
    let attempt = Path::new(provider_cwd).parent().unwrap();
    assert!(attempt
        .to_string_lossy()
        .contains("controller-scratch/attempts/"));
    assert_eq!(home, attempt.join("provider-home"));
    assert!(tmp.is_absolute());
    assert!(!tmp.starts_with(attempt));
    assert!(!tmp.exists(), "Cook scratch was released");
    assert_ne!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
    assert!(provider_observation["files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|file| file == ".gitconfig"));
    let candidate = aggregate.outcomes[0]
        .candidate
        .as_ref()
        .expect("candidate commit");
    crate::agent_task_promotion::validate_candidate_commit(&source, candidate).unwrap();
    // Harvest retains the candidate's diff as inspectable patch evidence
    // beside the commit, so it survives the attempt checkout being reaped.
    assert!(aggregate.outcomes[0]
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == "patch"));
}

#[test]
fn environment_stopped_provider_is_a_setup_failure() {
    let _home = super::common::artifact_home();
    for reason in [
        "rg: cannot execute binary file: Exec format error (exit 126)",
        "fatal: ambiguous argument 'origin/trunk': unknown revision",
    ] {
        let fake = node_pi(&format!("answer({reason:?});"));
        let outcome =
            run_provider_command(&fake.request("environment-stop"), &fake.provider(), None);
        assert_eq!(
            outcome.failure_classification,
            Some(AgentTaskFailureClassification::CapabilityMissing),
            "{outcome:?}"
        );
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::Failed);
        assert!(outcome.candidate.is_none());
        assert!(outcome.diagnostics.iter().any(|d| d.data["next_action"]
            .as_str()
            .is_some_and(|a| a.starts_with("homeboy runner doctor "))));
    }
}

#[test]
fn remapped_lab_cook_rejects_runner_snapshot_drift_before_provider_spawn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (controller, runner) = remapped_cook_source(&temp);
    let marker = temp.path().join("provider-started");
    let (mut request, provider) = request(
        "cook-provider",
        format!(
            "node {}",
            script(&format!(
                "let fs=require('fs'); fs.writeFileSync({:?}, 'started'); process.stdout.write(JSON.stringify({{schema:'homeboy/agent-task-outcome/v1',task_id:'cook-provider',status:'succeeded'}}));",
                marker.display().to_string()
            ))
        ),
    );
    request.workspace.root = Some(runner.display().to_string());
    request.metadata = serde_json::json!({
        "cook_workspace_identity": crate::agent_task_workspace_identity::attest_workspace(&controller)
            .expect("attest controller source"),
    });
    let mut plan = AgentTaskPlan::new("runner-drift-cook", vec![request]);
    crate::agent_task_service::bind_runner_snapshot_workspace_attestations(&mut plan)
        .expect("bind runner snapshot");
    std::fs::rename(runner.join(".git"), runner.join("replaced-git-directory"))
        .expect("replace runner git directory");
    std::fs::create_dir(runner.join(".git")).expect("new runner git directory");

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .run(plan);

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.committed_harvest_git_failed"
    );
    assert!(
        !marker.exists(),
        "provider must not start after runner drift"
    );
}

#[test]
fn remapped_lab_cook_retry_retains_controller_predecessor_and_rebinds_directory_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (controller, runner) = remapped_cook_source(&temp);
    let (mut request, _) = request("cook-provider", "true".to_string());
    request.workspace.root = Some(runner.display().to_string());
    let controller_identity = crate::agent_task_workspace_identity::attest_workspace(&controller)
        .expect("attest controller source");
    WorkspaceEvidence::Identity.set(&mut request.metadata, controller_identity);
    let mut plan = AgentTaskPlan::new("remapped-lab-cook-retry", vec![request]);

    crate::agent_task_service::bind_runner_snapshot_workspace_attestations(&mut plan)
        .expect("bind runner snapshot");
    crate::agent_task_service::bind_runner_snapshot_workspace_attestations(&mut plan)
        .expect("rebind resumed runner snapshot");

    let metadata = &plan.tasks[0].metadata;
    assert_eq!(
        WorkspaceEvidence::Identity.get(metadata).unwrap()["git_representation"],
        "directory"
    );
    assert_eq!(
        WorkspaceEvidence::Predecessor.get(metadata).unwrap()["git_representation"],
        "pointer_file",
        "resume must retain the controller attestation as provenance"
    );
    assert!(
        crate::agent_task_workspace_identity::workspace_matches_attestation(
            &runner,
            WorkspaceEvidence::Identity.get(metadata).unwrap()
        )
    );
}

#[test]
fn isolated_cook_rejects_source_identity_drift_before_snapshotting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = linked_cook_source(&temp);
    let marker = temp.path().join("provider-started");
    let command = format!(
        "node {}",
        script(&format!(
            "let fs=require('fs'); fs.writeFileSync({:?}, 'started'); process.stdout.write(JSON.stringify({{schema:'homeboy/agent-task-outcome/v1',task_id:'cook-provider',status:'succeeded'}}));",
            marker.display().to_string()
        ))
    );
    let (mut request, provider) = request("cook-provider", command);
    request.workspace.root = Some(source.display().to_string());
    request.metadata = serde_json::json!({
        "cook_workspace_identity": crate::agent_task_workspace_identity::attest_workspace(&source)
            .expect("attest source"),
    });
    std::fs::write(source.join(".git"), "gitdir: ../replaced-gitdir\n")
        .expect("replace source gitdir reference");

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .run(AgentTaskPlan::new("source-drift-cook", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.committed_harvest_git_failed"
    );
    assert!(
        !marker.exists(),
        "provider must not start after source drift"
    );
}

#[test]
fn scheduler_dispatches_builtin_pi_event_stream_without_extensions() {
    let _home = super::common::artifact_home();
    let fake = super::super::test_pi::FakePi::success();
    let request = fake.request("native-pi");
    let providers = super::super::discovery::discover_agent_task_executor_providers();
    assert_eq!(providers.len(), 1);
    let outcome = run_provider_command_once(&request, &providers[0]);
    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded,
        "{outcome:?}"
    );
}

#[test]
fn scheduler_dispatches_pi_declared_outputs() {
    let fake = node_pi("answer(JSON.stringify({outputs:{issue_number:3447}}));");
    let mut request = fake.request("task-a");
    request.output_declarations = serde_json::from_value(json!([{"schema":"homeboy/agent-task-output-declaration/v1","name":"issue_number","required":true}])).unwrap();
    let provider = fake.provider();
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-a", vec![request]));

    assert_eq!(aggregate.totals.succeeded, 1);
    assert_eq!(
        aggregate.outcomes[0].status,
        AgentTaskOutcomeStatus::Succeeded
    );
    assert_eq!(aggregate.outcomes[0].outputs["issue_number"], json!(3447));
}

#[test]
fn cook_admission_and_production_provider_execute_the_first_ready_fallback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let marker = temp.path().join("executed.json");
    let inference = node_pi(&format!("fs.writeFileSync({:?},JSON.stringify({{model:args[args.indexOf('--model')+1],config}}));answer('ready fallback');", marker));
    let fake = FakePi::with_probes(
        &format!(
            "exec {} \"$@\"",
            shell_quote(inference.command.to_str().unwrap())
        ),
        "printf 'test-pi\\n'",
        "printf 'test ready-model\\n'",
    );
    let mut task = fake.request("cook-ready-fallback");
    let provider = fake.provider();
    task.executor.model = Some("test/blocked-model".to_string());
    let catalog = AgentTaskProviderCatalog {
        providers: vec![provider.clone()],
        ..Default::default()
    };
    let mut plan = AgentTaskPlan::new("cook-production-readiness", vec![task]);
    plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
        entries: vec![
            AgentTaskProviderRotationEntry {
                model: Some("test/blocked-model".to_string()),
                ..Default::default()
            },
            AgentTaskProviderRotationEntry {
                model: Some("test/ready-model".to_string()),
                provider_config: json!({ "account": "ready-account" }),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    plan.options.execution_budget = AgentTaskExecutionBudget::new(1, 0, 0);

    admit_plan_provider_dispatchability(
        &mut plan,
        &catalog,
        &mut ProviderRuntimeReadinessCache::default(),
        None,
    )
    .expect("Cook admits the first ready production route");
    assert_eq!(plan.tasks[0].executor.model(), Some("test/blocked-model"));
    assert!(plan.tasks[0].executor.config.get("account").is_none());

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::from_catalog(catalog),
    ))
    .run(plan);

    assert_eq!(aggregate.status(), RunExecutionState::Succeeded);
    let executed: Value = serde_json::from_slice(&std::fs::read(marker).expect("execution marker"))
        .expect("execution identity");
    assert_eq!(executed["model"], "test/ready-model");
    assert_eq!(executed["config"]["account"], "ready-account");
    assert_eq!(
        aggregate.outcomes[0].metadata["execution_budget"]["executions_used"],
        1
    );
    assert_eq!(
        aggregate.outcomes[0].metadata["execution_budget"]["provider_rotations_used"],
        0
    );
}

#[test]
fn executor_materializes_runner_local_artifacts_for_no_op_and_editing_requests() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let roots = context.path_roots();
    let lifecycle_store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(roots.clone());
    let runner_root = roots.artifacts().to_path_buf();
    let controller_root = tempfile::tempdir().expect("controller root");
    let fake = node_pi("if(!path.isAbsolute(artifacts)||!fs.statSync(artifacts).isDirectory()||artifacts.startsWith(config.controller_root))process.exit(23);fs.writeFileSync(path.join(artifacts,launch.task_id+'.txt'),'captured');answer(artifacts);");
    let mut no_op = fake.request("task-no-op");
    let provider = fake.provider();
    no_op.executor.config["controller_root"] = json!(controller_root.path());
    no_op.executor.config["no_op"] = json!(true);
    let mut editing = no_op.clone();
    editing.task_id = "task-editing".to_string();
    editing.executor.config["no_op"] = json!(false);
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .with_lifecycle_store(lifecycle_store);

    let aggregate = scheduler.run(AgentTaskPlan::new(
        "runner-local-artifact-plan",
        vec![no_op, editing],
    ));

    // Pi reports both successful no-edit and editing tasks as succeeded.
    assert_eq!(
        aggregate.outcomes[0].status,
        AgentTaskOutcomeStatus::Succeeded
    );
    assert_eq!(
        aggregate.outcomes[1].status,
        AgentTaskOutcomeStatus::Succeeded
    );
    for outcome in &aggregate.outcomes {
        let path = PathBuf::from(outcome.summary.as_deref().expect("artifacts path"));
        assert!(path.starts_with(&runner_root));
        assert!(!path.starts_with(controller_root.path()));
        assert!(path.join(format!("{}.txt", outcome.task_id)).is_file());
    }
    assert_ne!(aggregate.outcomes[0].summary, aggregate.outcomes[1].summary);
}

#[test]
fn scheduler_reports_missing_extension_provider() {
    let (request, _provider) = request("task-missing-provider", "unused".to_string());
    let scheduler =
        AgentTaskScheduler::new(Arc::new(ExtensionProviderAgentTaskExecutor::default()));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-missing-provider", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].failure_classification,
        Some(AgentTaskFailureClassification::CapabilityMissing)
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.provider_missing"
    );
}

#[test]
fn scheduler_reports_provider_selector_mismatch() {
    let (mut request, mut provider) = request("task-selector-mismatch", "unused".to_string());
    request.executor.backend = "synthetic-runtime".to_string();
    request.executor.selector = Some("codex".to_string());
    provider.id = "example.synthetic-agent-task-executor".to_string();
    provider.backend = "synthetic-runtime".to_string();
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-selector-mismatch", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.provider_selector_mismatch"
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].data["available_provider_ids"],
        json!(["example.synthetic-agent-task-executor"])
    );
    assert!(aggregate.outcomes[0].diagnostics[0]
        .message
        .contains("matched selector"));
    assert!(aggregate.outcomes[0].diagnostics[0].data["hint"].is_null());
}

#[test]
fn scheduler_reports_missing_provider_capability() {
    let (mut request, provider) = request("task-missing-capability", "unused".to_string());
    request.executor.required_capabilities = vec!["workspace_write".to_string()];
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-missing-capability", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].failure_classification,
        Some(AgentTaskFailureClassification::CapabilityMissing)
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.provider_capability_unavailable"
    );
    // The selection-level diagnostic also names the layer it failed at.
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].data["layer"],
        json!("provider")
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].data["required_capabilities"],
        json!(["workspace_write"])
    );
}

#[test]
fn scheduler_rotates_from_an_incapable_plan_level_primary_to_a_capable_fallback() {
    let fake = FakePi::success();
    let mut request = fake.request("task-capability-rotation");
    let mut primary = fake.provider();
    primary.id = "test.primary".to_string();
    primary.capabilities.clear();
    let mut fallback = primary.clone();
    fallback.id = "test.fallback".to_string();
    fallback.capabilities = vec!["workspace_write".to_string()];
    request.executor.selector = Some(primary.id.clone());
    request.executor.required_capabilities = vec!["workspace_write".to_string()];
    let mut plan = AgentTaskPlan::new("plan-capability-rotation", vec![request]);
    plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
        entries: vec![AgentTaskProviderRotationEntry {
            selector: Some(fallback.id.clone()),
            ..Default::default()
        }],
        ..Default::default()
    });
    plan.options.execution_budget = AgentTaskExecutionBudget::new(1, 0, 0);

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![primary, fallback]),
    ))
    .run(plan);

    assert_eq!(aggregate.status(), RunExecutionState::Succeeded);
    assert_eq!(
        aggregate.outcomes[0].metadata["execution_budget"]["executions_used"],
        1
    );
    assert_eq!(
        aggregate.outcomes[0].metadata["execution_budget"]["provider_rotations_used"],
        0
    );
}

#[test]
fn policy_denial_prose_without_a_declared_structured_path_is_not_reclassified() {
    let path = "/state/provider-evidence/files/abc/input";
    let prose = format!("permission policy denied external_directory {path}");
    let fake = FakePi::new(&FakePi::answer(&prose));
    let mut request = fake.request("task-evidence-policy-prose");
    // Add to the config: replacing it drops the fake's `command`, and the
    // fallback is whatever real `pi` is on PATH.
    request.executor.config["evidence_inputs"] = json!([{"path": path, "read_only": true}]);
    let outcome = run_provider_command(&request, &fake.provider(), None);
    assert!(format!("{outcome:?}").contains(&prose), "{outcome:?}");
    assert_ne!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::PolicyDenied)
    );
}

/// A provider killed by an external SIGTERM must not be reported as
/// "the provider produced no output". The two failures have different causes
/// and different remediations, and collapsing them sends operators at the
/// provider when the real cause was the kill.
#[cfg(unix)]
#[test]
fn provider_external_sigterm_is_not_reported_as_empty_stdout() {
    let command = format!(
        "node {}",
        script("process.kill(process.pid, 'SIGTERM'); setInterval(() => {}, 1000);")
    );
    let (request, provider) = request("task-external-sigterm", command);

    let outcome = run_provider_command(&request, &provider, None);

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::ProviderError);
    assert_eq!(
        outcome.diagnostics[0].class, "agent_task.provider_signal_terminated",
        "{:?}",
        outcome.diagnostics
    );
    let data = &outcome.diagnostics[0].data;
    assert_eq!(data["signal"], json!(15));
    assert_eq!(data["signal_name"], json!("SIGTERM"));
    assert_eq!(data["exit_code"], serde_json::Value::Null);
    assert_eq!(data["termination_initiator"], json!("external_sigterm"));
    assert_eq!(data["homeboy_initiated_termination"], json!(false));
    assert_eq!(data["likely_oom_kill"], json!(false));
    assert_eq!(data["execution_deadline_unix_ms"], serde_json::Value::Null);
    assert!(outcome
        .summary
        .as_deref()
        .expect("summary")
        .contains("SIGTERM"));
}

/// SIGKILL with no captured output is the signature of the Linux OOM killer,
/// which is a real failure mode on both this host and CI runners. The
/// diagnostic has to say so instead of blaming the provider for silence it
/// could not have avoided.
#[cfg(unix)]
#[test]
fn provider_sigkill_records_probable_oom_context() {
    let command = format!(
        "node {}",
        // Distinct body length keeps this script file separate from the
        // SIGTERM script, which is keyed by body length.
        script("process.kill(process.pid, 'SIGKILL'); setInterval(() => {}, 10_000);")
    );
    let (request, provider) = request("task-external-sigkill", command);

    let outcome = run_provider_command(&request, &provider, None);

    assert_eq!(
        outcome.diagnostics[0].class, "agent_task.provider_signal_terminated",
        "{:?}",
        outcome.diagnostics
    );
    let data = &outcome.diagnostics[0].data;
    assert_eq!(data["signal"], json!(9));
    assert_eq!(data["signal_name"], json!("SIGKILL"));
    assert_eq!(data["termination_initiator"], json!("external_sigkill"));
    assert_eq!(data["likely_oom_kill"], json!(true));
    let hints = data["signal_remediation_hints"]
        .as_array()
        .expect("signal remediation hints");
    assert!(
        hints
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|hint| hint.contains("OOM")),
        "{hints:?}"
    );
}

#[test]
fn provider_empty_stdout_records_failed_run_with_executor_evidence() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let roots = context.path_roots();
    let lifecycle_store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(roots.clone());
    let fake = node_pi(
        "fs.writeSync(2,'x'.repeat(20000)+'provider emitted diagnostics but no outcome');process.exit(42);",

    );
    let request = fake.request("task-empty-stdout-recorded");
    let provider = fake.provider();
    let plan = AgentTaskPlan::new("plan-empty-stdout-recorded", vec![request]);
    let run_id = "run-empty-provider-output";
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .with_lifecycle_store(lifecycle_store.clone())
    .with_run_id(run_id);

    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submit plan");
    let aggregate = scheduler.run(plan.clone());
    let record = lifecycle_store
        .record_run_aggregate(run_id, &plan, &aggregate)
        .expect("record aggregate");

    assert_eq!(
        record.state(),
        homeboy_lifecycle_contract::RunExecutionState::Failed
    );
    assert_eq!(aggregate.outcomes[0].status, AgentTaskOutcomeStatus::Failed);
    let diagnostic = aggregate.outcomes[0]
        .diagnostics
        .iter()
        .find(|d| d.class == "agent_task.provider_process_failed")
        .expect("process failure context");
    assert_eq!(diagnostic.data["exit_code"], json!(42));
    let stderr = diagnostic.data["stderr"].as_str().expect("stderr capture");
    assert!(stderr.ends_with("provider emitted diagnostics but no outcome"));
    assert!(stderr.len() <= 16 * 1024);
    assert!(aggregate.outcomes[0]
        .evidence_refs
        .iter()
        .any(|reference| reference.kind == "executor-result"));
    let spans = lifecycle_store
        .open_observation_initialized()
        .unwrap()
        .phase_spans(run_id)
        .unwrap();
    assert_eq!(
        spans
            .spans
            .iter()
            .filter(|span| span.id == "provider")
            .count(),
        1
    );
    let command = spans
        .spans
        .iter()
        .find(|span| span.id == "provider.command")
        .expect("real provider execution persists its timing");
    assert_eq!(
        command.status,
        homeboy_engine_primitives::phase_timing::PhaseStatus::Failed
    );
    assert!(command.duration_ms.unwrap() > 0.0);
    assert!(record.latest_executor_evidence.is_some());
    assert!(record
        .artifact_refs
        .iter()
        .any(|reference| reference.kind == "executor-result"));
}

/// #21118: the scheduler's deadline stops an agent whose worktree holds a
/// deliberate break. The same session gets one turn, with tools, to restore it
/// and report before the candidate is harvested. An agent that stays silent
/// leaves a candidate marked incomplete, with no review form.
#[test]
fn scheduler_deadline_lets_a_stopped_agent_settle_its_candidate() {
    let _home = super::common::artifact_home();
    let form = json!({"outputs":{"review_form":{
        "pr_title": "fix(sync): keep the guard",
        "summary": "Keeps the guard.",
        "what_changed": ["Keep the guard."],
        "completion": "complete"
    }}});
    // Each case waits out its own deadline, so run them side by side.
    std::thread::scope(|cases| {
        for (settle, expected) in [
            (
                format!(
                    "case \"$*\" in *--no-tools*) exit 1;; esac\nprintf 'fixed\\n' > provider-change.txt\n{}",
                    FakePi::answer(&form.to_string())
                ),
                "fixed\n",
            ),
            ("exit 1".to_string(), "broken\n"),
        ] {
            cases.spawn(move || {
                let confirms = expected == "fixed\n";
                let temp = tempfile::tempdir().expect("tempdir");
                let source = linked_cook_source(&temp);
                let fake = FakePi::new(&format!(
                    "if [ -e \"$0.stopped\" ]; then\n{settle}\nexit\nfi\n: > \"$0.stopped\"\nprintf 'broken\\n' > provider-change.txt\nexec sleep 20"
                ));
                let mut request = fake.request(&format!("cook-timeout-{confirms}"));
                request.workspace.root = Some(source.display().to_string());
                request.limits.timeout_ms = Some(3_000);
                request.limits.max_timeout_ms = Some(3_000);
                request.output_declarations = vec![
                    crate::agent_task_review_dossier::review_form_output_declaration(
                        crate::agent_task_review_dossier::PrTitlePolicy::ConventionalCommit,
                    ),
                ];

                let aggregate = AgentTaskScheduler::new(Arc::new(
                    ExtensionProviderAgentTaskExecutor::with_providers(vec![fake.provider()]),
                ))
                .run(AgentTaskPlan::new("timeout-harvest", vec![request]));

                let outcome = &aggregate.outcomes[0];
                assert_eq!(
                    outcome.status,
                    AgentTaskOutcomeStatus::CandidateRecoverable,
                    "{outcome:#?}"
                );
                assert_eq!(outcome.metadata["timeout_recovery"]["incomplete"], true);
                assert_eq!(
                    outcome.outputs["review_form"].is_object(),
                    confirms,
                    "{outcome:#?}"
                );
                let candidate = outcome.candidate.as_ref().expect("harvested candidate");
                let change = homeboy_test_support::git::GitFixture::new(&source).execute(&[
                    "show",
                    &format!("{}:provider-change.txt", candidate.candidate_sha),
                ]);
                assert_eq!(String::from_utf8_lossy(&change.stdout), expected);
            });
        }
    });
}

/// Replace this thread's provider monitor clock until the guard drops.
fn provider_clock(mut clock: impl FnMut(u64, u64) -> std::time::Duration + 'static) -> impl Drop {
    use super::super::command_runner::TEST_PROVIDER_ELAPSED;
    struct ResetClock;
    impl Drop for ResetClock {
        fn drop(&mut self) {
            TEST_PROVIDER_ELAPSED.with(|hook| hook.replace(None));
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    TEST_PROVIDER_ELAPSED.with(|hook| {
        hook.replace(Some(Box::new(move |progress, current_deadline| {
            assert!(
                std::time::Instant::now() < deadline,
                "waiting for provider progress; progress={progress}, deadline={current_deadline}"
            );
            clock(progress, current_deadline)
        })))
    });
    ResetClock
}

#[test]
fn provider_timeout_persists_bounded_redacted_last_activity() {
    const SECRET_ENV: &str = "HOMEBOY_TIMEOUT_TEST_SECRET";
    const SECRET: &str = "timeout-secret-value";
    std::env::set_var(SECRET_ENV, SECRET);
    struct ClearSecret;
    impl Drop for ClearSecret {
        fn drop(&mut self) {
            std::env::remove_var(SECRET_ENV);
        }
    }
    let _clear_secret = ClearSecret;

    let command = format!(
        "node {}",
        script("process.stderr.write('x'.repeat(20000) + process.env.HOMEBOY_TIMEOUT_TEST_SECRET); setInterval(() => {}, 1000);")
    );
    let (mut request, provider) = request("task-timeout-evidence", command);
    request.limits.timeout_ms = Some(3_000);
    request.executor.secret_env = vec![SECRET_ENV.to_string()];

    // Expire the deadline one monitor pass after the first output, however long
    // Node takes to start. Zero would read as "no progress yet".
    let mut seen = false;
    let _clock = provider_clock(move |progress, _| {
        let expired = seen;
        seen |= progress > 0;
        std::time::Duration::from_millis(if expired { 3_600_000 } else { 1 })
    });
    let outcome = run_provider_command(&request, &provider, Some("run-timeout-evidence"));

    let diagnostic = outcome
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.class == "agent_task.provider_timeout")
        .expect("timeout diagnostic");
    assert!(
        diagnostic.data["output_event_count"]
            .as_u64()
            .unwrap_or_default()
            >= 1
    );
    assert_eq!(diagnostic.data["stdout_bytes"], json!(0));
    assert!(diagnostic.data["stderr_bytes"].as_u64().unwrap_or_default() > 16 * 1024);
    assert_eq!(diagnostic.data["last_activity"]["kind"], json!("stderr"));
    assert_eq!(diagnostic.data["stderr_tail_truncated"], json!(true));
    assert!(
        diagnostic.data["stderr_tail"]
            .as_str()
            .unwrap_or_default()
            .len()
            <= 16 * 1024
    );
    assert!(!diagnostic.data.to_string().contains(SECRET));
    assert!(diagnostic.data.to_string().contains("[redacted]"));
    assert_eq!(
        diagnostic.data["log_lookup"],
        json!("homeboy runs logs run-timeout-evidence")
    );
    assert_eq!(
        diagnostic.data["provider_boundary_evidence"],
        json!("executor-result")
    );
}

#[test]
fn scheduler_deadline_names_the_in_flight_pi_tool_call() {
    let fake = node_pi(
        r#"
const session = args[args.indexOf('--session') + 1];
function write(message) {
    fs.appendFileSync(session, JSON.stringify({type:'message',timestamp:new Date().toISOString(),message})+'\n');
}
const call = (id, command) => ({type:'toolCall',id,name:'bash',arguments:{command}});
write({role:'assistant',content:[call('done','echo completed'),call('running','cargo test ' + 'x'.repeat(300))]});
write({role:'toolResult',toolCallId:'done'});
setInterval(() => {}, 1000);
"#,
    );
    let mut request = fake.request("task-deadline-tool-call");
    let provider = fake.provider();
    request.limits.timeout_ms = Some(3_000);
    // The session write counts as progress; without a cap it earns extensions.
    request.limits.max_timeout_ms = Some(3_000);
    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .run(AgentTaskPlan::new("plan-deadline-tool-call", vec![request]));
    let outcome = &aggregate.outcomes[0];
    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Timeout,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::ProviderTimeoutToolCallInFlight)
    );
    assert!(outcome.summary.as_deref().unwrap().contains("cargo test"));
    let tool = outcome
        .diagnostics
        .iter()
        .find(|item| item.class == crate::agent_task_provider::TOOL_CALL_IN_FLIGHT)
        .unwrap();
    let command = tool.data["command"].as_str().unwrap();
    assert!(command.starts_with("cargo test "));
    assert!(command.ends_with('…'));
    assert!(tool.data["elapsed_ms"].as_u64().unwrap() > 0);
}

#[test]
fn expired_execution_deadline_returns_typed_outcome_without_spawning_provider() {
    let (mut request, provider) = request("task-deadline", "missing-provider-command".to_string());
    request.limits.execution_deadline_unix_ms = Some(0);

    let outcome = run_provider_command(&request, &provider, None);

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);
    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Timeout)
    );
    assert_eq!(
        outcome.diagnostics[0].class,
        "agent_task.execution_deadline_exceeded"
    );
    assert_eq!(
        outcome.diagnostics[0].data["completed_phase"],
        "provider_execution"
    );
    assert_eq!(outcome.diagnostics[0].data["remaining_budget_ms"], 0);
}

/// Restores the process-global timeout override even if the test panics.
struct DefaultTimeoutOverride;

impl DefaultTimeoutOverride {
    fn set(value: &str) -> Self {
        std::env::set_var("HOMEBOY_AGENT_TASK_TEST_DEFAULT_PROVIDER_TIMEOUT_MS", value);
        Self
    }
}

impl Drop for DefaultTimeoutOverride {
    fn drop(&mut self) {
        std::env::remove_var("HOMEBOY_AGENT_TASK_TEST_DEFAULT_PROVIDER_TIMEOUT_MS");
    }
}

#[test]
fn provider_default_timeout_returns_structured_outcome_without_explicit_timeout() {
    let _lock = DEFAULT_TIMEOUT_ENV_LOCK
        .lock()
        .expect("default timeout env lock");
    let _override = DefaultTimeoutOverride::set("50");
    let fake = super::super::test_pi::FakePi::new("sleep 20");
    let mut request = fake.request("task-default-timeout");
    let provider = fake.provider();
    // This test is specifically about the *default*, so drop the explicit
    // timeout the shared fixture now pins.
    request.limits.timeout_ms = None;

    let outcome = run_provider_command(&request, &provider, None);

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);
    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Timeout)
    );
    assert_eq!(outcome.diagnostics[0].class, "agent_task.provider_timeout");
    assert_eq!(outcome.diagnostics[0].data["timeout_ms"], json!(50));
}

#[test]
fn cargo_cache_io_failure_is_reported_before_provider_spawn() {
    use homeboy_core::test_support::{with_isolated_home, EnvVarGuard};

    with_isolated_home(|home| {
        let root = home.path().join("shared-targets");
        fs::write(&root, "not a directory").unwrap();
        let _root = EnvVarGuard::set("HOMEBOY_CARGO_TARGET_ROOT", &root);
        let workspace = tempfile::tempdir().expect("workspace");
        fs::write(
            workspace.path().join("homeboy.json"),
            r#"{"id":"cargo-fixture","managed_execution":{"shared_cargo_target":true}}"#,
        )
        .unwrap();
        let marker = home.path().join("provider-started");
        let fake = FakePi::new(&format!("touch {}", shell_quote(marker.to_str().unwrap())));
        let mut request = fake.request("cargo-cache-unavailable");
        request.workspace.root = Some(workspace.path().display().to_string());
        let mut plan = AgentTaskPlan::new("cargo-cache-io-failure", vec![request]);
        plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
            entries: vec![
                AgentTaskProviderRotationEntry {
                    model: Some("test/model".to_string()),
                    ..Default::default()
                },
                AgentTaskProviderRotationEntry {
                    model: Some("test/fallback".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let run_id = "cook-with-broken-cache";
        let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store");
        crate::agent_task_lifecycle::submit_plan_in_store(&store, &plan, Some(run_id))
            .expect("submit Cook");
        let aggregate = AgentTaskScheduler::new(Arc::new(
            ExtensionProviderAgentTaskExecutor::with_providers(vec![fake.provider()]),
        ))
        .with_lifecycle_store(store.clone())
        .with_run_id(run_id)
        .run(plan);

        let record = store.read_record(run_id).expect("durable Cook run");
        assert_eq!(record.provider_executions_consumed(), 0);
        assert_eq!(
            record.metadata["provider_executions"][0]["state"],
            "admission_refused"
        );
        let outcome = &aggregate.outcomes[0];
        assert_eq!(
            outcome.failure_classification,
            Some(AgentTaskFailureClassification::ExecutionFailed),
            "{outcome:?}"
        );
        let diagnostic = outcome
            .diagnostics
            .iter()
            .find(|d| d.class == crate::agent_task_provider::CARGO_CACHE_UNAVAILABLE)
            .unwrap();
        let lease = &diagnostic.data["lease"];
        let path = lease["target_path"].as_str().unwrap();
        assert!(std::path::Path::new(path).starts_with(&root));
        assert!(diagnostic.message.contains(path));
        assert!(diagnostic
            .message
            .contains(lease["lease_identity"].as_str().unwrap()));
        assert!(diagnostic
            .message
            .contains(lease["os_error"].as_str().unwrap()));
        assert_eq!(outcome.metadata["execution_budget"]["executions_used"], 0);
        assert!(!outcome
            .diagnostics
            .iter()
            .any(|d| d.class == "agent_task.provider_rotation_exhausted"));
        assert!(outcome.metadata["provider_rotation"].is_null());
        assert!(!marker.exists());
    });
}

/// Runs the real executor on a clock that stands still until the
/// `stalled_model` route has written `marker`, then moves past the liveness
/// window on every pass. The stall is therefore judged after that evidence
/// exists, however long the fixture took to start. Other routes never run out
/// of time.
struct StallAfterMarker {
    executor: ExtensionProviderAgentTaskExecutor,
    stalled_model: &'static str,
    marker: PathBuf,
}

impl AgentTaskExecutorAdapter for StallAfterMarker {
    fn provider_route_capacity_key(&self, request: &AgentTaskRequest) -> String {
        self.executor.provider_route_capacity_key(request)
    }

    fn provider_route_readiness(
        &self,
        request: &AgentTaskRequest,
    ) -> crate::agent_task_scheduler::ProviderRouteReadiness {
        self.executor.provider_route_readiness(request)
    }

    fn record_provider_outcome(
        &self,
        request: &AgentTaskRequest,
        capacity_key: &str,
        outcome: &AgentTaskOutcome,
    ) {
        self.executor
            .record_provider_outcome(request, capacity_key, outcome);
    }

    fn execute(
        &self,
        request: AgentTaskRequest,
        context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let stalls = request.executor.model() == Some(self.stalled_model);
        let _clock = stall_clock(
            request.limits.liveness_timeout_ms.expect("liveness limit"),
            {
                let marker = self.marker.clone();
                move || stalls && fs::read(&marker).is_ok_and(|bytes| !bytes.is_empty())
            },
        );
        self.executor.execute(request, context)
    }
}

/// A provider clock that expires the liveness window once `evidence` holds.
fn stall_clock(liveness_ms: u64, evidence: impl Fn() -> bool + 'static) -> impl Drop {
    provider_clock(move |progress, _| {
        std::time::Duration::from_millis(if evidence() {
            progress + liveness_ms
        } else {
            1
        })
    })
}

#[test]
fn stalled_provider_is_killed_and_rotates_to_configured_fallback() {
    let pid_path = unique_state_path("stalled-child");
    let _ = fs::remove_file(&pid_path);
    let pid = pid_path.to_string_lossy().replace('\\', "\\\\");
    let fake = node_pi(&format!("if(args[args.indexOf('--model')+1]==='test/fallback'){{answer('fallback completed');}}else{{fs.writeFileSync('{pid}',String(process.pid));setInterval(()=>{{}},1000);}}"));
    let routes = FakePi::with_probes(
        &format!(
            "exec {} \"$@\"",
            shell_quote(fake.command.to_str().unwrap())
        ),
        "printf 'test-pi\\n'",
        "printf 'test model\\ntest fallback\\n'",
    );
    let request = routes.request("task-stalled-rotation");
    let scheduler = AgentTaskScheduler::new(Arc::new(StallAfterMarker {
        executor: ExtensionProviderAgentTaskExecutor::with_providers(vec![routes.provider()]),
        stalled_model: "test/model",
        marker: pid_path.clone(),
    }));
    let mut plan = AgentTaskPlan::new("plan-stalled-rotation", vec![request]);
    plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
        entries: vec![AgentTaskProviderRotationEntry {
            model: Some("test/fallback".to_string()),
            ..AgentTaskProviderRotationEntry::default()
        }],
        liveness_timeout_ms: Some(5_000),
        ..AgentTaskProviderRotationPolicy::default()
    });

    let aggregate = scheduler.run(plan);

    assert_eq!(
        aggregate.status(),
        RunExecutionState::Succeeded,
        "{aggregate:?}"
    );
    let attempts = aggregate.outcomes[0]
        .metadata
        .pointer("/provider_rotation/attempts")
        .and_then(Value::as_array)
        .expect("rotation evidence");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["failure_classification"], json!("stalled"));
    assert_eq!(attempts[1]["backend"], json!("pi"));
    assert_eq!(attempts[1]["model"], json!("test/fallback"));

    let child_pid = fs::read_to_string(&pid_path).expect("stalled child wrote pid");
    assert!(
        !std::process::Command::new("kill")
            .args(["-0", child_pid.trim()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("check child process")
            .success(),
        "liveness timeout must reap the provider child"
    );
    let _ = fs::remove_file(&pid_path);
}

#[test]
fn silent_provider_hits_explicit_or_default_liveness_deadline_before_wall_timeout() {
    for explicit in [true, false] {
        let fake = super::super::test_pi::FakePi::new("sleep 20");
        let mut request = fake.request("task-liveness-silent");
        let provider = fake.provider();
        request.limits.timeout_ms = Some(500);
        request.limits.liveness_timeout_ms = explicit.then_some(50);

        let outcome = if explicit {
            run_provider_command_once(&request, &provider)
        } else {
            crate::agent_task_timeout::with_default_provider_liveness_timeout_ms(50, || {
                run_provider_command_once(&request, &provider)
            })
        };

        assert_eq!(outcome.status, AgentTaskOutcomeStatus::ProviderError);
        assert_eq!(
            outcome.failure_classification,
            Some(AgentTaskFailureClassification::Stalled)
        );
        let diagnostic = &outcome.diagnostics[0];
        assert_eq!(diagnostic.class, "agent_task.provider_liveness_timeout");
        assert_eq!(diagnostic.data["deadline"], json!("liveness"));
        assert_eq!(diagnostic.data["liveness_timeout_ms"], json!(50));
        assert_eq!(diagnostic.data["timeout_ms"], json!(500));
        assert_eq!(diagnostic.data["runtime_progress_events"], json!(0));
    }
}

#[test]
fn wall_timeout_precedes_an_equal_default_liveness_deadline() {
    let fake = super::super::test_pi::FakePi::new("sleep 20");
    let mut request = fake.request("task-liveness-timeout-precedence");
    let provider = fake.provider();
    request.limits.timeout_ms = Some(50);
    request.limits.liveness_timeout_ms = None;

    let outcome = crate::agent_task_timeout::with_default_provider_liveness_timeout_ms(50, || {
        run_provider_command_once(&request, &provider)
    });

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);
    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Timeout)
    );
    assert_eq!(outcome.diagnostics[0].class, "agent_task.provider_timeout");
    assert_eq!(outcome.diagnostics[0].data["deadline"], json!("wall_clock"));
    assert_eq!(
        outcome.diagnostics[0].data["liveness_timeout_ms"],
        json!(50)
    );
    assert_eq!(outcome.diagnostics[0].data["timeout_ms"], json!(50));
}

#[test]
fn parent_visible_progress_keeps_provider_alive_until_wall_deadline() {
    let fake = super::super::test_pi::FakePi::new("while :; do printf '.' >&2; sleep 0.01; done");
    let mut request = fake.request("task-liveness-progress");
    let provider = fake.provider();
    request.limits.timeout_ms = Some(500);
    request.limits.liveness_timeout_ms = Some(300);

    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);
    assert_eq!(outcome.diagnostics[0].class, "agent_task.provider_timeout");
    assert_eq!(outcome.diagnostics[0].data["deadline"], json!("wall_clock"));
    assert_eq!(
        outcome.diagnostics[0].data["liveness_timeout_ms"],
        json!(300)
    );
    assert_eq!(outcome.diagnostics[0].data["timeout_ms"], json!(500));
}

/// A fake Pi that spawns one quiet descendant running `work` and answers when
/// it exits. With `tool_call_in_flight`, it first records an unanswered tool
/// call in its session, as Pi does while a bash tool runs.
#[cfg(target_os = "linux")]
fn quiet_descendant_command(work: &str, tool_call_in_flight: bool) -> String {
    let tool_call = if tool_call_in_flight {
        "let session=process.argv[process.argv.indexOf('--session')+1]; \
         fs.appendFileSync(session, JSON.stringify({type:'message',timestamp:new Date().toISOString(),message:{role:'assistant',content:[{type:'toolCall',id:'call-1',name:'bash',arguments:{command:'npm test > /tmp/npmtest.log'}}]}})+'\\n'); "
    } else {
        // An idle Pi session: the last assistant turn requested no tool.
        "let session=process.argv[process.argv.indexOf('--session')+1]; \
         fs.appendFileSync(session, JSON.stringify({type:'message',timestamp:new Date().toISOString(),message:{role:'assistant',content:[{type:'text',text:'thinking'}]}})+'\\n'); "
    };
    format!(
        "node {}",
        script(&format!(
            "let fs=require('fs'); let cp=require('child_process'); {tool_call}\
             let child=cp.spawn(process.execPath,['-e',{}],{{stdio:'ignore'}}); \
             child.on('exit',()=>process.stdout.write(JSON.stringify({{type:'message_end',message:{{role:'assistant',stopReason:'stop',content:[{{type:'text',text:'quiet tool completed'}}]}}}})));",
            serde_json::to_string(work).expect("child script JSON")
        ))
    )
}

#[cfg(target_os = "linux")]
#[test]
fn quiet_cpu_descendant_survives_provider_liveness_window() {
    let command =
        quiet_descendant_command("let end=Date.now()+3000; while(Date.now()<end){}", true);
    let (mut request, provider) = request("task-liveness-descendant-cpu", command);
    request.limits.timeout_ms = Some(10_000);
    request.limits.liveness_timeout_ms = Some(1_000);

    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded,
        "{outcome:?}"
    );
    assert_eq!(outcome.summary.as_deref(), Some("quiet tool completed"));
}

/// A provider waiting on a tool call whose child is busy writing a log (e.g.
/// `npm test > /tmp/npmtest.log`) is working, and must survive the liveness
/// window. Regression for the #19761 revert.
#[cfg(target_os = "linux")]
#[test]
fn in_flight_tool_call_with_log_writing_descendant_survives_provider_liveness_window() {
    let temp = tempfile::tempdir().expect("external evidence directory");
    let evidence = temp.path().join("tool.log");
    let command = quiet_descendant_command(
        &format!(
            "let fs=require('fs'); let log={}; let timer=setInterval(()=>fs.appendFileSync(log,'working\\n'),100); setTimeout(()=>{{clearInterval(timer);}},3000);",
            serde_json::to_string(&evidence).expect("external path JSON")
        ),
        true,
    );
    let (mut request, provider) = request("task-liveness-descendant-io", command);
    request.limits.timeout_ms = Some(10_000);
    request.limits.liveness_timeout_ms = Some(1_000);

    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded,
        "{outcome:?}"
    );
    assert!(fs::metadata(evidence).expect("tool evidence").len() >= 100);
}

/// An idle provider with no tool call in flight is not kept alive by a
/// descendant's trickle of timer wakeups and log writes (#19753).
#[cfg(target_os = "linux")]
#[test]
fn idle_provider_with_trickling_descendant_hits_provider_liveness_deadline() {
    let temp = tempfile::tempdir().expect("external evidence directory");
    let evidence = temp.path().join("keepalive.log");
    let command = quiet_descendant_command(
        &format!(
            "let fs=require('fs'); let log={}; setInterval(()=>fs.appendFileSync(log,'tick\\n'),100); setTimeout(()=>process.exit(0),10000);",
            serde_json::to_string(&evidence).expect("external path JSON")
        ),
        false,
    );
    let (mut request, provider) = request("task-liveness-descendant-trickle", command);
    request.limits.timeout_ms = Some(20_000);
    request.limits.liveness_timeout_ms = Some(1_000);

    let started = std::time::Instant::now();
    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Stalled),
        "{outcome:?}"
    );
    assert_eq!(
        outcome.diagnostics[0].class,
        "agent_task.provider_liveness_timeout"
    );
    assert!(
        fs::metadata(&evidence).is_ok_and(|metadata| metadata.len() > 0),
        "the descendant must have been trickling"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "an idle provider must not survive on descendant trickle"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn quiet_idle_descendant_still_hits_provider_liveness_deadline() {
    let command = quiet_descendant_command("setTimeout(()=>{},10000);", false);
    let (mut request, provider) = request("task-liveness-descendant-idle", command);
    request.limits.timeout_ms = Some(20_000);
    request.limits.liveness_timeout_ms = Some(1_000);

    let started = std::time::Instant::now();
    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Stalled)
    );
    assert_eq!(
        outcome.diagnostics[0].class,
        "agent_task.provider_liveness_timeout"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "idle tool must not survive to completion"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn quiet_active_descendant_still_hits_absolute_execution_deadline() {
    let command = quiet_descendant_command("while(true){}", true);
    let (mut request, provider) = request("task-liveness-descendant-wall", command);
    request.limits.timeout_ms = Some(10_000);
    request.limits.liveness_timeout_ms = Some(1_000);
    request.limits.execution_deadline_unix_ms =
        Some(crate::agent_task_timeout::now_unix_ms() + 3_000);

    let started = std::time::Instant::now();
    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Timeout,
        "{outcome:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(8));
}

/// A runtime that streams telemetry into any runtime artifact is still
/// working, and must not be killed as stalled.
///
/// Regression for #13623: liveness filtered artifacts by file name, so a Pi
/// Cook writing `cook-homeboy-pi-runtime-stdout.log` was killed at the
/// liveness deadline while that file already held 94KB. Each script writes
/// only to one artifact and keeps its stdout silent until the end, so the
/// artifact is the only evidence of life.
#[test]
fn runtime_artifact_activity_keeps_provider_alive_until_completion() {
    for artifact in ["provider-progress.jsonl", "task-runtime-stdout.log"] {
        let fake = node_pi(&format!("let log=path.join(artifacts,{artifact:?}); let timer=setInterval(()=>fs.appendFileSync(log,'working\\n'),10); setTimeout(()=>{{clearInterval(timer);answer('completed while streaming');}},900);"));
        let mut request = fake.request("task-liveness-runtime-artifact");
        let provider = fake.provider();
        request.limits.timeout_ms = Some(1_500);
        request.limits.liveness_timeout_ms = Some(500);

        let outcome = run_provider_command_once(&request, &provider);

        assert_eq!(
            outcome.status,
            AgentTaskOutcomeStatus::Succeeded,
            "{artifact}: {outcome:?}"
        );
        assert_eq!(
            outcome.summary.as_deref(),
            Some("completed while streaming")
        );
    }
}

#[test]
fn workspace_file_activity_keeps_silent_provider_alive_until_completion() {
    // Reproduces #13626: a CLI agent that edits files without ever writing to
    // stdout/stderr until its final JSON result is still doing real,
    // verifiable work. Only the workspace on disk can prove that, so the
    // liveness watchdog must treat file activity there as progress rather
    // than killing (and mis-filing as `stalled`) a provider that is silently
    // producing a valid patch. The provider here writes a new file every
    // 100ms for 3 seconds straight — well past the 1.2s liveness deadline it
    // would have tripped under process-chatter-only liveness — and prints
    // nothing at all until it is done.
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = linked_cook_source(&temp);
    let fake = node_pi("let i=0;let timer=setInterval(()=>fs.writeFileSync('agent-edit-'+(++i)+'.txt','edit\\n'),100);setTimeout(()=>{clearInterval(timer);answer('completed silently after workspace edits');},3000);");
    let mut request = fake.request("task-liveness-workspace-activity");
    let provider = fake.provider();
    request.workspace.root = Some(workspace.display().to_string());
    request.limits.timeout_ms = Some(10_000);
    request.limits.liveness_timeout_ms = Some(1_200);

    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded,
        "a provider silently editing its workspace must not be killed as stalled: {outcome:?}"
    );
    assert_ne!(
        outcome.failure_classification,
        Some(AgentTaskFailureClassification::Stalled)
    );
    assert_eq!(
        outcome.summary.as_deref(),
        Some("completed silently after workspace edits")
    );

    let files_changed = crate::agent_task_service::worktree_files_changed(&workspace)
        .expect("git status readable after the run");
    assert!(
        files_changed >= 10,
        "provider must have kept editing the workspace throughout the run, saw {files_changed} changed file(s)"
    );
}

#[test]
fn stalled_provider_retains_declared_attempt_workspace_artifact() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = linked_cook_source(&temp);
    let command = format!(
        "node {}",
        script("let fs=require('fs'); fs.writeFileSync('partial.patch','retained partial patch\\n'); process.stderr.write('artifact written\\n'); setInterval(() => {}, 1000);")
    );
    let (mut request, provider) = request("task-stalled-artifact", command);
    request.workspace.root = Some(workspace.display().to_string());
    request.metadata = serde_json::json!({
        "cook_attempt_workspace_identity": crate::agent_task_workspace_identity::attest_workspace(&workspace)
            .expect("attest workspace"),
    });
    request.artifact_declarations = vec![AgentTaskArtifactDeclaration {
        name: "partial_patch".to_string(),
        artifact_type: Some("patch".to_string()),
        artifact_schema: None,
        path: Some("partial.patch".to_string()),
        required: true,
        description: None,
        metadata: Value::Null,
    }];
    request.limits.liveness_timeout_ms = Some(5_000);

    let partial = workspace.join("partial.patch");
    let _clock = stall_clock(5_000, move || {
        fs::read(&partial).is_ok_and(|bytes| bytes == b"retained partial patch\n")
    });
    let outcome = run_provider_command_once(&request, &provider);

    assert_eq!(outcome.status, AgentTaskOutcomeStatus::ProviderError);
    let artifact = outcome.artifacts.first().expect("retained artifact");
    let path = std::path::Path::new(artifact.path.as_deref().expect("finalized path"));
    assert_eq!(
        std::fs::read(path).expect("retained bytes"),
        b"retained partial patch\n"
    );
    assert_eq!(artifact.size_bytes, Some(23));
    assert_eq!(
        artifact.sha256,
        Some(homeboy_core::artifact_metadata::sha256_file(path).expect("retained hash"))
    );
    assert_eq!(artifact.metadata["executor_artifact_finalized"], true);
}

#[test]
fn provider_command_receives_executor_config_env() {
    let fake = super::super::test_pi::FakePi::new(&format!(
        "test \"$HOMEBOY_AGENT_TASK_PROVIDER_ID\" = pi.agent-task-executor || exit 23\nprintf '%s' \"$HOMEBOY_AGENT_TASK_EXECUTOR_CONFIG_JSON\" | grep configured >/dev/null || exit 24\nprintf '%s' \"$HOMEBOY_AGENT_TASK_EXECUTOR_CONFIG_JSON\" | grep /evidence/site >/dev/null || exit 25\n{}",
        super::super::test_pi::FakePi::answer("pi.agent-task-executor"),
    ));
    let mut request = fake.request("task-config");
    let provider = fake.provider();
    request.executor.config["marker"] = json!("configured");
    // A 2,000-file directory manifest is larger than one Linux environment
    // string (128 KiB); the provider still spawns and sees the location (#17913).
    let entries: Vec<Value> = (0..2000)
        .map(|index| json!({ "path": format!("pages/page-{index:04}/index.html"), "sha256": "0".repeat(64), "size_bytes": 1024 }))
        .collect();
    request.executor.config["evidence_inputs"] = json!([{
        "id": "site",
        "path": "/evidence/site",
        "read_only": true,
        "transport": "directory",
        "entries": entries,
    }]);
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-config", vec![request]));

    assert_eq!(aggregate.totals.succeeded, 1, "{aggregate:?}");
    assert_eq!(
        aggregate.outcomes[0].summary.as_deref(),
        Some("pi.agent-task-executor")
    );
}

#[test]
fn provider_attempts_receive_distinct_allocated_runtime_tmpdirs() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let roots = context.path_roots();
    let lifecycle_store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(roots.clone());
    let state = unique_state_path("scratch-attempts");
    let state_path = state.to_string_lossy().replace('\\', "\\\\");
    let fake = node_pi(&format!("let tmp=config.runtime_env.TMPDIR;let entries=[];try{{entries=JSON.parse(fs.readFileSync('{state_path}','utf8'));}}catch(_){{}}entries.push({{tmp,keep:config.runtime_env.KEEP}});fs.writeFileSync('{state_path}',JSON.stringify(entries));if(entries.length===1)process.exit(42);answer(tmp);"));
    let mut request = fake.request("task-scratch-retry");
    let provider = fake.provider();
    request.executor.config["runtime_env"] = json!({"KEEP":"preserved"});
    let mut plan = AgentTaskPlan::new("plan-scratch-retry", vec![request]);
    plan.options.retry.max_attempts = 2;
    plan.options.retry.retryable_failure_classifications =
        vec![AgentTaskFailureClassification::ExecutionFailed];

    let aggregate = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ))
    .with_lifecycle_store(lifecycle_store)
    .run(plan);

    assert_eq!(aggregate.totals.succeeded, 1);
    let attempts: Vec<Value> =
        serde_json::from_str(&fs::read_to_string(&state).expect("attempt records"))
            .expect("attempt JSON");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["keep"], "preserved");
    assert_eq!(attempts[1]["keep"], "preserved");
    assert_ne!(attempts[0]["tmp"], attempts[1]["tmp"]);
    for attempt in &attempts {
        let tmpdir = PathBuf::from(attempt["tmp"].as_str().expect("TMPDIR"));
        assert!(tmpdir.is_dir());
    }
    let first_tmpdir = PathBuf::from(attempts[0]["tmp"].as_str().expect("TMPDIR"));
    let scratch_root =
        fs::canonicalize(roots.data().join("controller-scratch/attempts")).expect("scratch root");
    first_tmpdir
        .strip_prefix(scratch_root)
        .expect("scratch root");
    let index: Value = serde_json::from_str(
        &fs::read_to_string(roots.data().join("controller-scratch/resources.json"))
            .expect("scratch index"),
    )
    .expect("scratch index JSON");
    let resources = index["resources"].as_array().expect("scratch resources");
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["lifecycle_state"], "released");
    assert_eq!(resources[0]["terminal_reason"], "retry");
    assert_eq!(resources[1]["lifecycle_state"], "released");
    assert_eq!(resources[1]["terminal_reason"], "succeeded");
}

#[test]
fn provider_command_receives_only_the_declared_launch_environment() {
    let secret_name = format!("HOMEBOY_TEST_DECLARED_LAUNCH_SECRET_{}", std::process::id());
    let ambient_name = format!("HOMEBOY_TEST_UNDECLARED_LAUNCH_ENV_{}", std::process::id());
    std::env::set_var(&secret_name, "declared-secret");
    std::env::set_var(&ambient_name, "must-not-leak");
    let fake = node_pi(&format!("if(process.env.{secret_name}!=='declared-secret'||process.env.{ambient_name}!==undefined||JSON.stringify(launch).includes('declared-secret')||launch.task_id!=='task-declared-launch-env'||launch.schema!=='homeboy/agent-task-provider-launch-context/v1')process.exit(23);answer('launch context checked');"));
    let mut request = fake.request("task-declared-launch-env");
    let provider = fake.provider();
    request.executor.secret_env = vec![secret_name.clone()];
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new(
        "plan-declared-launch-env",
        vec![request],
    ));

    assert_eq!(aggregate.totals.succeeded, 1, "{aggregate:?}");
    std::env::remove_var(secret_name);
    std::env::remove_var(ambient_name);
}

#[test]
fn provider_command_receives_canonical_secret_env_plan_without_values() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let secret_name = format!("HOMEBOY_TEST_AGENT_TASK_PLAN_SECRET_{}", std::process::id());
    std::env::set_var(&secret_name, "hydrated-secret");
    let fake = node_pi(&format!("let plan=JSON.parse(process.env.{});if(!plan.secret_env_names.includes('{secret_name}')||JSON.stringify(plan).includes('hydrated-secret')||process.env['{secret_name}']!=='hydrated-secret')process.exit(23);answer(JSON.stringify(plan));", homeboy_core::secret_env_plan::AGENT_TASK_SECRET_ENV_PLAN_JSON_ENV));
    let mut request = fake.request("task-secret-env-plan");
    let mut provider = fake.provider();
    provider.invocation.env.push(
        serde_json::from_value(json!({
            "name": secret_name,
            "source": "secret_env"
        }))
        .expect("secret env reference"),
    );
    request.executor.secret_env = vec![secret_name.clone()];
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-secret-env-plan", vec![request]));

    assert_eq!(aggregate.totals.succeeded, 1);
    assert!(!aggregate.outcomes[0]
        .summary
        .as_deref()
        .unwrap_or_default()
        .contains("hydrated-secret"));
    std::env::remove_var(secret_name);
}

#[test]
fn missing_declared_secret_env_fails_before_provider_spawn() {
    let secret_name = format!(
        "HOMEBOY_TEST_MISSING_AGENT_TASK_SECRET_{}",
        std::process::id()
    );
    std::env::remove_var(&secret_name);
    let command = format!(
        "node {}",
        script("throw new Error('provider should not run');")
    );
    let (mut request, provider) = request("task-missing-secret-env", command);
    request.executor.secret_env = vec![secret_name.clone()];
    let scheduler = AgentTaskScheduler::new(Arc::new(
        ExtensionProviderAgentTaskExecutor::with_providers(vec![provider]),
    ));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-missing-secret-env", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].failure_classification,
        Some(AgentTaskFailureClassification::InvalidInput)
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.secret_env_missing"
    );
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].data["missing_secret_env"],
        json!([secret_name])
    );
}

#[test]
fn fixture_backend_produces_deterministic_smoke_artifacts() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let artifact_root = tempfile::tempdir().expect("artifact root");
    let (mut request, _provider) = request("task-fixture", "unused".to_string());
    request.executor.backend = "fixture".to_string();
    request.executor.config = json!({
        "artifact_root": artifact_root.path().display().to_string(),
        "changed_file": "docs/smoke.md"
    });
    let scheduler =
        AgentTaskScheduler::new(Arc::new(ExtensionProviderAgentTaskExecutor::default()));

    let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
    homeboy_core::paths::assert_isolated_test_data_root(store.roots().data());
    let aggregate = scheduler
        .with_lifecycle_store(store)
        .run(AgentTaskPlan::new("plan-fixture", vec![request]));

    assert_eq!(aggregate.totals.succeeded, 1);
    let outcome = &aggregate.outcomes[0];
    assert_eq!(outcome.status, AgentTaskOutcomeStatus::Succeeded);
    // The fixture edits the attempt workspace like a real provider; it reports
    // no patch artifact (#16303).
    assert!(!outcome
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == "patch"));
    assert!(outcome
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == "agent_result"));
    assert!(outcome
        .evidence_refs
        .iter()
        .any(|evidence| evidence.kind == "transcript"));
}

#[test]
fn fixture_provider_timeout_retains_edits_but_not_a_clean_worktree() {
    homeboy_core::test_support::with_isolated_home(|_| {
        for mode in ["timeout", "liveness_timeout", "clean_timeout"] {
            let temp = tempfile::tempdir().unwrap();
            let source = linked_cook_source(&temp);
            let (mut request, _) = request("timeout-fixture", "unused".to_string());
            request.executor.backend = "fixture".to_string();
            request.executor.config = json!({"mode": mode});
            request.workspace.root = Some(source.display().to_string());
            let run_id = format!("fixture-{mode}");
            let plan = AgentTaskPlan::new(&run_id, vec![request]);
            crate::agent_task_lifecycle::submit_plan(&plan, Some(&run_id)).unwrap();
            crate::agent_task_service::run_submitted(
                run_id.clone(),
                Arc::new(ExtensionProviderAgentTaskExecutor::default()),
            )
            .unwrap();
            let aggregate = crate::agent_task_lifecycle::read_aggregate(&run_id).unwrap();
            let outcome = &aggregate.outcomes[0];
            if mode == "clean_timeout" {
                assert_eq!(aggregate.status(), RunExecutionState::Failed);
                assert!(outcome.candidate.is_none());
            } else {
                assert_eq!(
                    aggregate.status(),
                    RunExecutionState::CandidateRecoverable,
                    "{outcome:?}"
                );
                assert_eq!(
                    outcome.failure_classification,
                    Some(AgentTaskFailureClassification::Timeout)
                );
                assert_eq!(outcome.metadata["timeout_recovery"]["incomplete"], true);
                let candidate = outcome.candidate.as_ref().expect("captured candidate");
                let output = homeboy_test_support::git::GitFixture::new(&source)
                    .execute(&["rev-parse", &format!("refs/homeboy/candidates/{run_id}")]);
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap().trim(),
                    candidate.candidate_sha
                );
            }
        }
    });
}

#[test]
fn fixture_backend_classifies_empty_runtime_bundle() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let artifact_root = tempfile::tempdir().expect("artifact root");
    let (mut request, _provider) = request("task-empty-runtime", "unused".to_string());
    request.executor.backend = "fixture".to_string();
    request.executor.config = json!({
        "artifact_root": artifact_root.path().display().to_string(),
        "mode": "empty_runtime_bundle"
    });
    let scheduler =
        AgentTaskScheduler::new(Arc::new(ExtensionProviderAgentTaskExecutor::default()));

    let aggregate = scheduler.run(AgentTaskPlan::new("plan-empty-runtime", vec![request]));

    assert_eq!(aggregate.totals.failed, 1);
    assert_eq!(
        aggregate.outcomes[0].diagnostics[0].class,
        "agent_task.fixture_empty_runtime_bundle"
    );
    assert!(aggregate.outcomes[0]
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == "runtime_bundle"));
}

#[test]
fn is_transient_provider_error_classifies_transient_and_permanent_text() {
    // Transient network/provider blips.
    assert!(is_transient_provider_error(
        "Network error ... cURL error 28: Operation timed out after 15000ms"
    ));
    assert!(is_transient_provider_error("connection reset by peer"));
    assert!(is_transient_provider_error("503 Service Unavailable"));
    assert!(is_transient_provider_error("HTTP 502 Bad Gateway"));
    assert!(!is_transient_provider_error("429 Too Many Requests"));

    // Permanent failures must not be treated as transient.
    assert!(!is_transient_provider_error(
        "401 Unauthorized: invalid token"
    ));
    assert!(!is_transient_provider_error(
        "400 Bad Request: validation failed"
    ));
    assert!(!is_transient_provider_error("404 Not Found"));
    assert!(!is_transient_provider_error(
        "malformed JSON in provider output"
    ));
    assert!(!is_transient_provider_error(
        "provider output path /tmp/homeboy-500abc/stdout.json was malformed"
    ));
}

/// Node script that increments a counter file and emits `error` as the
/// provider error for the first `fail_until` attempts, then a success
/// outcome. Used to prove transient retries recover.
fn transient_then_success_script(state_path: &Path, fail_until: u32, error: &str) -> String {
    let state = state_path.to_string_lossy().replace('\\', "\\\\");
    let error = serde_json::to_string(error).expect("error literal");
    script(&format!(
        "let fs=require('fs'); \
         let p='{state}'; let n=0; try {{ n=parseInt(fs.readFileSync(p,'utf8'))||0; }} catch(e) {{}} \
         n+=1; fs.writeFileSync(p, String(n)); \
         let message = n <= {fail_until} \
           ? {{role:'assistant',stopReason:'error',errorMessage:{error},content:[]}} \
           : {{role:'assistant',stopReason:'stop',content:[{{type:'text',text:'recovered'}}]}}; \
         process.stdout.write(JSON.stringify({{type:'message_end',message}})+'\\n');", 
    ))
}

/// Node script that increments a counter file and always emits `message` as
/// the provider error.
fn provider_error_script(state_path: &Path, message: &str) -> String {
    let state = state_path.to_string_lossy().replace('\\', "\\\\");
    let message = serde_json::to_string(message).expect("message literal");
    script(&format!(
        "let fs=require('fs'); \
         let p='{state}'; let n=0; try {{ n=parseInt(fs.readFileSync(p,'utf8'))||0; }} catch(e) {{}} \
         n+=1; fs.writeFileSync(p, String(n)); \
         process.stdout.write(JSON.stringify({{type:'message_end',message:{{role:'assistant',stopReason:'error',errorMessage:{message},content:[]}}}})+'\\n');",
    ))
}

fn unique_state_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "homeboy-transient-retry-{}-{}-{}.count",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ))
}

#[test]
fn provider_retries_transient_error_then_succeeds() {
    for (label, error) in [
        (
            "curl-28",
            "Network error ... cURL error 28: Operation timed out after 15000ms",
        ),
        // Anthropic capacity overload (HTTP 529), as Pi surfaces it.
        (
            "overloaded",
            r#"{"type":"error","error":{"details":null,"type":"overloaded_error","message":"Overloaded"},"request_id":"req_011ChP3p82s23drvuUF58jEz"}"#,
        ),
    ] {
        let state_path = unique_state_path(label);
        let _ = fs::remove_file(&state_path);
        let command = format!(
            "node {}",
            transient_then_success_script(&state_path, 2, error)
        );
        let (request, provider) = request("task-transient-recover", command);

        let outcome = run_provider_command(&request, &provider, None);

        assert_eq!(
            outcome.status,
            AgentTaskOutcomeStatus::Succeeded,
            "{label}: transient blip should be retried until it recovers"
        );
        let attempts: u32 = fs::read_to_string(&state_path)
            .ok()
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or_default();
        assert_eq!(
            attempts, 3,
            "{label}: two transient failures plus one success"
        );
        assert!(
            outcome
                .diagnostics
                .iter()
                .any(|d| d.class == "agent_task.provider_transient_retry"),
            "{label}: recovery should be surfaced as a diagnostic"
        );
        let _ = fs::remove_file(&state_path);
    }
}

#[test]
fn provider_http_errors_keep_status_and_body_and_classify_route_retryability() {
    for (label, message, status, classification, attempts) in [
        (
            "http-400",
            r#"400 Bad Request: {"error":"unsupported parameter: reasoning","api_key":"sk-live-secret-value"}"#,
            400,
            AgentTaskFailureClassification::ProviderRequestRejected,
            1,
        ),
        (
            "http-429",
            "429 Too Many Requests",
            429,
            AgentTaskFailureClassification::RateLimited,
            1,
        ),
        (
            "http-503",
            "503 Service Unavailable",
            503,
            AgentTaskFailureClassification::Transient,
            PROVIDER_TRANSIENT_MAX_ATTEMPTS,
        ),
    ] {
        let state_path = unique_state_path(label);
        let _ = fs::remove_file(&state_path);
        let command = format!("node {}", provider_error_script(&state_path, message));
        let (request, provider) = request(&format!("task-{label}"), command);

        let outcome = run_provider_command(&request, &provider, None);

        assert_eq!(outcome.status, AgentTaskOutcomeStatus::ProviderError);
        assert_eq!(
            outcome.failure_classification,
            Some(classification),
            "{label}"
        );
        let executed: u32 = fs::read_to_string(&state_path)
            .ok()
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or_default();
        assert_eq!(executed, attempts, "{label} same-route attempts");
        let http = outcome
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.class == format!("provider_http_{status}"))
            .unwrap_or_else(|| panic!("{label} keeps a typed provider_http diagnostic"));
        assert_eq!(http.data["status"], status);
        assert_eq!(
            http.data["retryable"],
            classification != AgentTaskFailureClassification::ProviderRequestRejected
        );
        let body = http.data["body"].as_str().expect("response body");
        assert!(
            body.contains(message.split(':').next().unwrap()),
            "{label}: {body}"
        );
        assert!(
            !body.contains("sk-live-secret-value"),
            "{label} body is redacted"
        );
        // Only a transient failure spends the bounded same-route retry budget.
        assert_eq!(
            outcome.diagnostics.iter().any(|d| {
                d.class == "agent_task.provider_transient_retry"
                    && d.data["retries_exhausted"] == json!(true)
            }),
            classification == AgentTaskFailureClassification::Transient,
            "{label} retry exhaustion"
        );
        // A plain HTTP status carries no usage-cap reset time.
        assert!(!outcome.diagnostics.iter().any(|diagnostic| {
            diagnostic.class
                == crate::agent_task_provider::AGENT_TASK_PROVIDER_USAGE_CAP_DIAGNOSTIC_CLASS
        }));
        let _ = fs::remove_file(&state_path);
    }
}

#[test]
fn a_flat_rate_usage_limit_is_classified_rate_limited_and_carries_its_reset_time() {
    // #13644: "5-hour usage limit reached. Resets in 3hr 3min." (pi-go)
    // is not a generic rate-limit blip Homeboy should retry blindly — it is a
    // known, temporary cap with a computable reset time rotation can act on.
    // `#20437`: the router reports pool exhaustion as a 401 naming its reset;
    // that is temporary capacity, not an authentication failure.
    for (label, message, exact_reset) in [
        (
            "pi-go",
            "5-hour usage limit reached. Resets in 3hr 3min.",
            None,
        ),
        (
            "router-pools",
            r#"401 {"type":"error","error":{"type":"authentication_error","message":"no usable account in pools shared for cook-heavy (openai-codex: 2 accounts, anthropic: 4 accounts; next reset 2026-12-09T02:14:33.098Z)"}}"#,
            Some("2026-12-09T02:14:33.098Z"),
        ),
    ] {
        let fake = node_pi(&format!(
            "failure({});",
            serde_json::to_string(message).unwrap()
        ));
        let request = fake.request(&format!("task-usage-cap-{label}"));
        let provider = fake.provider();

        let outcome = run_provider_command(&request, &provider, None);

        assert_eq!(
            outcome.failure_classification,
            Some(AgentTaskFailureClassification::RateLimited),
            "{label}"
        );
        let reset_at = crate::agent_task_provider::reset_at_from_outcome(&outcome)
            .unwrap_or_else(|| panic!("{label}: usage-cap diagnostic naming the reset time"));
        match exact_reset {
            Some(exact) => assert_eq!(
                reset_at,
                exact.parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
                "{label}"
            ),
            None => assert!(
                reset_at > chrono::Utc::now(),
                "the reported reset time must be in the future relative to when the cap was observed"
            ),
        }
    }
}

#[test]
fn a_provider_still_making_progress_is_extended_past_its_base_timeout() {
    let root = tempfile::tempdir().expect("clock fixture");
    let release = root.path().join("extended");
    let fake = node_pi(&format!(
        "let t=setInterval(()=>{{process.stderr.write('.'); if(fs.existsSync({})){{clearInterval(t);answer('finished after the base deadline');}}}},20);",
        serde_json::to_string(&release).unwrap()
    ));
    let mut request = fake.request("task-timeout-extended");
    let provider = fake.provider();
    request.limits.timeout_ms = Some(1_000);
    request.limits.max_timeout_ms = Some(5_000);
    request.limits.liveness_timeout_ms = Some(2_000);

    // Advance past the base deadline only after the real output reader has
    // observed progress. Release the provider only after the monitor actually
    // extends that deadline, not after an assumed amount of wall-clock time.
    let observed_extension = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let extended = Arc::clone(&observed_extension);
    let _clock = provider_clock(move |progress, current_deadline| {
        if current_deadline > 1_000 {
            extended.store(true, std::sync::atomic::Ordering::SeqCst);
            std::fs::write(&release, "extended").expect("release provider after extension");
        }
        std::time::Duration::from_millis(if progress > 0 { 1_100 } else { 0 })
    });
    let outcome = run_provider_command_once(&request, &provider);

    assert!(
        observed_extension.load(std::sync::atomic::Ordering::SeqCst),
        "provider must finish only after its deadline was extended: {outcome:?}"
    );
    assert_eq!(
        outcome.status,
        AgentTaskOutcomeStatus::Succeeded,
        "{outcome:?}"
    );
    assert_eq!(
        outcome.summary.as_deref(),
        Some("finished after the base deadline")
    );
}

#[test]
fn provider_progress_cannot_extend_timeout_past_the_cap() {
    let fake = FakePi::new("while :; do printf '.' >&2; sleep 0.02; done");
    let provider = fake.provider();
    for (cap, extends) in [(150, false), (400, true)] {
        let mut request = fake.request("task-timeout-capped");
        request.limits.timeout_ms = Some(150);
        request.limits.max_timeout_ms = Some(cap);
        request.limits.liveness_timeout_ms = Some(2_000);

        let outcome = run_provider_command_once(&request, &provider);

        assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout, "cap={cap}");
        let diagnostic = outcome
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.class == "agent_task.provider_timeout")
            .expect("timeout diagnostic");
        assert_eq!(diagnostic.data["timeout_ms"], json!(150));
        assert_eq!(diagnostic.data["timeout_cap_ms"], json!(cap));
        assert_eq!(diagnostic.data["effective_timeout_ms"], json!(cap));
        let extensions = diagnostic.data["timeout_extensions"]
            .as_u64()
            .expect("extension count");
        assert_eq!(extensions > 0, extends, "cap={cap}");
    }
}
