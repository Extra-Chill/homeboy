use super::*;
use crate::agent_task_lifecycle::gate_logs::TRUNCATED;
use homeboy_engine_primitives::command::{CaptureMetadata, SupervisedCommandTermination};
use homeboy_engine_primitives::test_execution::{
    TestExecutionPlan, REVIEW_TEST_DEADLINE_ENV, SUITE_TIMEOUT_ENV,
};
use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

fn apply_gate_timeouts(
    process: &mut Command,
    environment_mode: AgentTaskGateEnvironmentMode,
    command: &str,
    timeout: Option<Duration>,
    declared_plan: Option<&TestExecutionPlan>,
    supervised: bool,
) {
    if let Some(plan) = declared_plan {
        let (name, value) = plan.suite_timeout_env();
        process.env(name, value);
    } else if let Some(timeout) = timeout {
        if is_component_review_test(command) {
            let seconds = timeout.as_secs();
            // Keep the outer wall clock authoritative. Reserve up to five
            // minutes for setup and reporting, scaled down for short gates.
            let suite_seconds = (seconds - (seconds / 6).min(300)).max(1);
            let review_seconds = (seconds - (seconds / 30).min(60)).max(1);
            let explicit_suite_budget = process
                .get_envs()
                .find(|(name, _)| *name == SUITE_TIMEOUT_ENV)
                .map_or_else(
                    || {
                        environment_mode == AgentTaskGateEnvironmentMode::Inherit
                            && std::env::var_os(SUITE_TIMEOUT_ENV).is_some()
                    },
                    |(_, value)| value.is_some(),
                );
            if !explicit_suite_budget {
                process.env(SUITE_TIMEOUT_ENV, suite_seconds.to_string());
            }
            process.env(REVIEW_TEST_DEADLINE_ENV, review_seconds.to_string());
        } else if supervised {
            // Preserve the legacy deadline export for other shell gates.
            process.env(SUITE_TIMEOUT_ENV, timeout.as_secs().to_string());
        }
    }
}

#[cfg(test)]
pub(crate) fn run_gate_command(
    cwd: &Path,
    index: usize,
    command: &str,
) -> Result<AgentTaskGateReport> {
    run_gate_command_with_policy(
        cwd,
        index,
        command,
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
    )
}

#[cfg(test)]
pub(crate) fn run_gate_command_with_policy(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
) -> Result<AgentTaskGateReport> {
    run_gate_command_with_policy_and_runtime_tmpdir(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        None,
    )
}

#[cfg(test)]
pub(crate) fn run_gate_command_with_policy_and_runtime_tmpdir(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
) -> Result<AgentTaskGateReport> {
    run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        &AgentTaskGateEnvironmentPolicy::default(),
        &[],
    )
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "gate execution inputs remain explicit across lifecycle and provider boundaries"
)]
pub(crate) fn run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
) -> Result<AgentTaskGateReport> {
    run_gate_command_with_supervision(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        None,
        gate_environment,
        package_artifacts,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "supervision callbacks and durable gate inputs remain independently auditable"
)]
pub fn run_gate_command_with_supervision(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    supervision: Option<&GateSupervision>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
) -> Result<AgentTaskGateReport> {
    run_gate_command_with_source(
        cwd,
        index,
        command,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        supervision,
        gate_environment,
        package_artifacts,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "promotion supplies its verified source to the shared executor"
)]
pub(crate) fn run_gate_command_with_source(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    supervision: Option<&GateSupervision>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
    source: Option<&PromotionGateSource<'_>>,
) -> Result<AgentTaskGateReport> {
    run_gate_argv_with_supervision(
        cwd,
        index,
        legacy_gate_argv(command),
        command,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        supervision,
        gate_environment,
        package_artifacts,
        None,
        source,
    )
    .map(|mut report| {
        report.invocation = Some(AgentTaskGateInvocation::LegacyShell {
            command: command.to_string(),
            shell: LegacyGateShell::NonInteractive,
        });
        report
    })
}

/// Execute a declared test adapter as argv. This is deliberately separate from
/// the legacy shell-gate wrapper above: persisted declared commands never pass
/// through a shell or need their outcome reconstructed from English output.
#[expect(
    clippy::too_many_arguments,
    reason = "supervision callbacks and durable gate inputs remain independently auditable"
)]
pub fn run_declared_test_with_supervision(
    cwd: &Path,
    index: usize,
    plan: &homeboy_engine_primitives::test_execution::TestExecutionPlan,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    supervision: Option<&GateSupervision>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
) -> Result<AgentTaskGateReport> {
    run_declared_test_with_source(
        cwd,
        index,
        plan,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        supervision,
        gate_environment,
        package_artifacts,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "promotion supplies its verified source to the shared executor"
)]
pub(crate) fn run_declared_test_with_source(
    cwd: &Path,
    index: usize,
    plan: &homeboy_engine_primitives::test_execution::TestExecutionPlan,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    supervision: Option<&GateSupervision>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
    source: Option<&PromotionGateSource<'_>>,
) -> Result<AgentTaskGateReport> {
    let argv = plan
        .declared_command()
        .map_err(|message| Error::invalid_argument("test_execution_plan", message))?
        .to_vec();
    let label = homeboy_engine_primitives::shell::quote_args(&argv);
    run_gate_argv_with_supervision(
        cwd,
        index,
        argv,
        &label,
        visibility,
        reveal_policy,
        runtime_tmpdir,
        supervision,
        gate_environment,
        package_artifacts,
        Some(plan),
        source,
    )
    .map(|mut report| {
        report.invocation = Some(AgentTaskGateInvocation::DeclaredTest { plan: plan.clone() });
        report
    })
}

pub(super) fn gate_phase_name(label: Option<&str>, command: &str, index: usize) -> String {
    let source = label.map_or_else(
        || {
            let line = command
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with("set "))
                .unwrap_or_default();
            gate_command_phase_source(line)
        },
        Cow::Borrowed,
    );
    let mut slug = String::new();
    for ch in source.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() == 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("gate.gate-{index}")
    } else {
        format!("gate.{slug}")
    }
}

fn gate_command_phase_source(line: &str) -> Cow<'_, str> {
    // Keep the raw spelling for the slug, including quotes and escapes.
    static LEADING_ASSIGNMENTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^(?:[A-Za-z_][A-Za-z0-9_]*=(?:'[^']*'|"(?:[^"\\]|\\.)*"|\\.|[^\s'"\\;|&()<>])*(?:[ \t]+|$))+"#)
            .expect("leading shell assignments")
    });
    static COMMIT_ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:[[:xdigit:]]{40}|[[:xdigit:]]{64})\b").expect("full commit ID")
    });
    // An assignment-only line still needs a source for its phase name.
    let source = LEADING_ASSIGNMENTS
        .find(line)
        .map(|prefix| &line[prefix.end()..])
        .filter(|rest| !rest.is_empty() && !rest.starts_with([';', '|', '&', '#']))
        .unwrap_or(line);
    COMMIT_ID.replace_all(source, "")
}

#[expect(
    clippy::too_many_arguments,
    reason = "shell and declared gates share one process supervisor"
)]
pub(super) fn run_gate_argv_with_supervision(
    cwd: &Path,
    index: usize,
    command_vec: Vec<String>,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: Option<&Path>,
    supervision: Option<&GateSupervision>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
    declared_plan: Option<&homeboy_engine_primitives::test_execution::TestExecutionPlan>,
    promotion_source: Option<&PromotionGateSource<'_>>,
) -> Result<AgentTaskGateReport> {
    let demand_key = super::gate_weight::demand_key(&command_vec, declared_plan, gate_environment);
    let run = || {
        let mut timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current().into_guard(
            format!("roundtrip.{}", gate_phase_name(None, command, index)),
        );
        timing.observe();
        let report = run_gate_argv(
            cwd,
            index,
            command_vec.clone(),
            command,
            visibility,
            reveal_policy,
            GateExecution {
                promotion_source,
                materialized_workspace: None,
                runtime_tmpdir,
                timeout: supervision.map(|supervision| supervision.timeout),
                supervision,
                baseline_timeout_diagnostic: false,
                cpus: None,
                queued: Duration::ZERO,
            },
            gate_environment,
            package_artifacts,
            declared_plan,
        )
        .inspect(|report| {
            telemetry::record(report, demand_key.as_deref());
        });
        timing.complete(report.as_ref().map_or(true, |report| {
            matches!(
                report.status,
                AgentTaskGateStatus::Failed
                    | AgentTaskGateStatus::Unavailable
                    | AgentTaskGateStatus::Deferred
            )
        }));
        report
    };
    // Call sites that thread no explicit supervision still run inside the
    // declared scope a Lab request reads.
    let scope = crate::agent_task_promotion::active_gate_supervision();
    let cancelled = || {
        supervision
            .or(scope.as_deref())
            .is_some_and(|supervision| (supervision.is_cancelled)())
    };
    regate_after_supervision_stop(run, cancelled)
}

thread_local! {
    static CALLER_REGATES_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `operation` with its caller owning the re-gate of a gate that never
/// reached a verdict (#19693). The Cook re-runs the whole promotion of the
/// same candidate with backoff, so an inner immediate re-run would only
/// multiply gate runs on a host that is already overloaded.
pub(crate) fn with_caller_regating_unavailable<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALLER_REGATES_UNAVAILABLE.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(CALLER_REGATES_UNAVAILABLE.with(|slot| slot.replace(true)));
    operation()
}

thread_local! {
    static SUPPRESS_FAILURE_RERUN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn without_failure_rerun<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SUPPRESS_FAILURE_RERUN.with(|flag| flag.set(self.0));
        }
    }
    let _restore = Restore(SUPPRESS_FAILURE_RERUN.with(|flag| flag.replace(true)));
    run()
}

fn caller_regates_unavailable() -> bool {
    CALLER_REGATES_UNAVAILABLE.with(std::cell::Cell::get)
}

/// Run a gate, re-gating a supervision stop or environment failure once and
/// re-running a candidate failure once unless the command declared it final.
///
/// A supervision stop (wall-clock or no-progress limit) never reached the
/// command's verdict, so it is re-run once on the same candidate, under the
/// same declared budgets, without spending a provider attempt. A stop that
/// repeats is classified as unavailable verification, never a candidate
/// failure (#17958, #18554). A gate whose environment failed before a verdict
/// (for example a nested Homeboy command whose setup failed) is re-gated once
/// the same way; a repeat keeps its environment classification, which stops
/// the Cook at `gate_environment_unavailable`. A caller that re-gates the
/// candidate itself ([`with_caller_regating_unavailable`]) gets the first
/// result instead.
fn regate_after_supervision_stop(
    run: impl Fn() -> Result<AgentTaskGateReport>,
    cancelled: impl Fn() -> bool,
) -> Result<AgentTaskGateReport> {
    let mut report = run()?;
    let mut supervision_regate = None;
    if (report.stopped_by_supervision() || report.environment_unavailable())
        && !caller_regates_unavailable()
        && !cancelled()
    {
        supervision_regate = report.failure_evidence.take();
        report = run()?;
    }
    if report.stopped_by_supervision() {
        report.classify_supervision_stop_as_unavailable();
        report.supervision_regate = supervision_regate;
        return Ok(report);
    }
    report.supervision_regate = supervision_regate;
    if report.verdict_final {
        if let Some(evidence) = &mut report.failure_evidence {
            const NOTE: &str =
                "The gate declared this failure final, so Homeboy did not re-run it to confirm it.";
            evidence.summary.push_str(&format!("\n{NOTE}"));
            evidence.agent_feedback.push_str(&format!("\n{NOTE}"));
        }
        placement::rebuild_terminal_step(&mut report);
    }
    if SUPPRESS_FAILURE_RERUN.with(std::cell::Cell::get)
        || !report.reruns_on_failure()
        || cancelled()
    {
        return Ok(report);
    }
    // A command that ran and failed is re-run once in the same workspace: a
    // single failure under host load (a test timeout, a race) is not proof
    // against the candidate. Only a second failure refuses it.
    let mut rerun = run()?;
    rerun.supervision_regate = report.supervision_regate.take();
    if rerun.status != AgentTaskGateStatus::Succeeded {
        rerun.classify_supervision_stop_as_unavailable();
        return Ok(rerun);
    }
    Ok(AgentTaskGateReport {
        flaky: report.failure_evidence,
        ..rerun
    })
}

/// Comparison base carried by generated component lint gates, also used by
/// canonical Lab materialization to retain the commit object.
/// Look up a verdict without dependency, toolchain, or workspace setup.
/// Opaque package and extension inputs conservatively execute instead.
pub(crate) fn cached_gate(
    cwd: &Path,
    index: usize,
    argv: &[String],
    plan: Option<&homeboy_engine_primitives::test_execution::TestExecutionPlan>,
    gates: &VerifyGateOptions,
    visibility: AgentTaskGateVisibility,
    reveal: AgentTaskGateRevealPolicy,
    verified_tree: Option<&str>,
) -> Option<AgentTaskGateReport> {
    if !gates.gate_package_artifacts.is_empty() || gates.gate_environment.lab_runner.is_some() {
        return None;
    }
    let mut policy = gates.gate_environment.clone();
    policy.hydrate_rust_cache &= gates.hydrate_dependencies;
    policy.hydrate_dependencies &= gates.hydrate_dependencies;
    let scratch = tempfile::tempdir().ok()?;
    let selected = selected_gate_environment(&policy, Some(scratch.path())).ok()?;
    let mut process = Command::new(argv.first()?);
    process.args(&argv[1..]);
    selected.apply(&mut process);
    apply_gate_timeouts(
        &mut process,
        policy.mode,
        argv.get(2).map_or("", String::as_str),
        Some(gates.gate_timeout()),
        plan,
        true,
    );
    verdict::GateVerdict::prepare(
        cwd,
        &process,
        &policy,
        &selected.report,
        plan,
        None,
        verified_tree,
    )?
    .passed(index, visibility, reveal)
}

/// The literal revision a gate program pins with `HOMEBOY_LINT_BASE=<rev>`.
/// A value that the shell expands at runtime (`$B`, `$(git merge-base ...)`,
/// a backtick substitution) is not a revision Homeboy can resolve from the
/// program text, so it is left to the gate to resolve (#20111).
pub fn component_lint_base(command: &str) -> Option<&str> {
    command
        .split("HOMEBOY_LINT_BASE=")
        .nth(1)?
        .split_whitespace()
        .next()
        .filter(|base| !base.contains(['$', '`']))
}

#[expect(
    clippy::too_many_arguments,
    reason = "shell and declared gates share one process executor"
)]
pub(super) fn run_gate_argv(
    cwd: &Path,
    index: usize,
    command_vec: Vec<String>,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    execution: GateExecution<'_>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
    declared_plan: Option<&homeboy_engine_primitives::test_execution::TestExecutionPlan>,
) -> Result<AgentTaskGateReport> {
    if let Some(base) = component_lint_base(command) {
        if !homeboy_core::git::run_git_output(
            cwd,
            &["cat-file", "-e", &format!("{base}^{{commit}}")],
            "resolve gate base",
        )
        .is_ok_and(|output| output.status.success())
        {
            return Ok(placement::gate_non_execution_report(
                index,
                command_vec,
                visibility,
                reveal_policy,
                &Error::invalid_argument(
                    "gate.base",
                    format!("recorded Cook base {base} is unavailable"),
                ),
            ));
        }
    }
    let runner_id = gate_environment
        .lab_runner
        .clone()
        .map(Ok)
        .unwrap_or_else(|| {
            placement::declared_runner(command).map(|runner| runner.unwrap_or_default())
        })?;
    // Call sites that do not thread explicit supervision (for example the
    // verified-base differential replays) still run inside the declared
    // `with_gate_supervision` scope. Fall back to that scope before any
    // built-in default so the request the Lab runner enforces carries the
    // operator's declared budgets instead of silently replacing them
    // with 300s/1800s (#15856).
    let scope = crate::agent_task_promotion::active_gate_supervision();
    // An operator re-placement (#20563) decides where this gate runs: a
    // local one keeps it off the Lab, a Lab one names the runner.
    let placement_override = || {
        execution
            .supervision
            .or(scope.as_deref())
            .and_then(|policy| (policy.placement_override)())
    };
    let declared_lab = !runner_id.is_empty();
    let mut replaced_local = false;
    let runner_id = match placement_override() {
        Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Local) => {
            replaced_local = true;
            String::new()
        }
        Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab { runner_id }) => {
            runner_id
        }
        None => runner_id,
    };
    let dispatch_lab = |runner_id: String, command_vec: Vec<String>| {
        let supervision = execution.supervision.or(scope.as_deref());
        let candidate = match execution.promotion_source {
            Some(source) => source.candidate.clone(),
            None => crate::agent_task_promotion::candidate_fingerprint(&cwd.display().to_string())?,
        };
        let timeout_seconds = execution
            .timeout
            .or_else(|| supervision.map(|policy| policy.timeout))
            .unwrap_or(Duration::from_secs(1800))
            .as_secs();
        let mut environment =
            runner_extension_policy(gate_environment, cwd, std::slice::from_ref(&command_vec));
        // The auto policy belongs to the controller, not the runner request.
        environment.auto_offload = false;
        let request = placement::LabGateRequest {
            schema: placement::LabGateRequestSchema::V2,
            preflight_only: false,
            toolchains: vec![],
            runner_id,
            candidate_subpath: placement::candidate_subpath(cwd, &candidate)?,
            candidate,
            index,
            argv: command_vec,
            label: command.to_string(),
            visibility,
            reveal_policy,
            environment,
            required_environment_features: placement::required_environment_features(
                gate_environment,
            )?,
            package_artifacts: package_artifacts.to_vec(),
            declared_plan: declared_plan.cloned(),
            timeout_seconds,
            // A disabled (zero) no-progress window travels as the wall-clock
            // limit, which every runner version reads as "bounded by the gate
            // timeout only".
            no_progress_timeout_seconds: match supervision
                .map(|policy| policy.no_progress_timeout.as_secs())
                .unwrap_or(300)
            {
                0 => timeout_seconds.max(1),
                seconds => seconds,
            },
        };
        placement::dispatch(
            cwd,
            &request,
            supervision,
            execution.promotion_source.map(|source| source.destination),
        )
    };
    if !runner_id.is_empty() {
        // A job withdrawn from the Lab queue for a re-placement never ran:
        // the same gate runs at the new placement on this attempt.
        match dispatch_lab(runner_id, command_vec.clone()) {
            Err(error) if error.details[super::GATE_REPLACED_DETAIL] == true => {
                match placement_override() {
                    Some(homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab {
                        runner_id,
                    }) => return dispatch_lab(runner_id, command_vec),
                    _ => replaced_local = true,
                }
            }
            result => return result,
        }
    }
    // Every gate that reaches this point runs on this host. Runner-admitted
    // Lab gates call `run_gate_argv_local` directly and never pass here.
    if let Some(denial) = homeboy_core::placement_policy::local_denial() {
        return Err(homeboy_core::placement_policy::local_denied_by_host_error(
            &denial,
            "gate has no Lab runner and would run on this host",
            None,
            None,
        ));
    }
    let replaced_environment = replaced_local.then(|| {
        let mut environment = gate_environment.clone();
        environment.lab_runner = None;
        environment.auto_offload = false;
        environment
    });
    let gate_environment = replaced_environment.as_ref().unwrap_or(gate_environment);
    // Local placement queues through the host-wide gate admission the Lab
    // daemon on this host also charges (#18555), reserving the gate's
    // measured or declared CPU weight (#20171). Runner-admitted Lab gates
    // call `run_gate_argv_local` directly and are never queued twice.
    let weight = super::gate_weight::resolve(
        &command_vec,
        declared_plan,
        command,
        gate_environment,
        homeboy_core::host_load::host_cpu_count(),
    );
    let recheck = (gate_environment.auto_offload
        && !weight.light()
        && !pins_local_gate(command)
        && gate_environment.isolate_home
        && gate_environment.isolate_xdg)
        .then(|| {
            let mut last_probe = None::<std::time::Instant>;
            move |observation| {
                placement::auto_lab_placement(observation, || {
                    if last_probe.is_some_and(|last| last.elapsed() < Duration::from_secs(5)) {
                        return None;
                    }
                    let git = homeboy_core::git::run_git(
                        cwd,
                        &["rev-parse", "--is-inside-work-tree"],
                        "check auto Lab gate workspace",
                    )
                    .ok()?;
                    if git.trim() != "true" {
                        return None;
                    }
                    let features =
                        placement::required_environment_features(gate_environment).ok()?;
                    let runner = placement::active_transport().ready_auto_runner(&features);
                    // Back off from the observation's end, including a slow probe.
                    last_probe = Some(std::time::Instant::now());
                    runner
                })
            }
        });
    let (permit, wait) = match homeboy_engine_primitives::phase_timing::PhaseTimer::current().time(
        "stage.local_gate_admission",
        || {
            let mut last = None::<(String, std::time::Instant)>;
            let mut waiting_since = None;
            admission::acquire(
                cwd,
                index,
                weight,
                || {
                    execution
                        .supervision
                        .is_some_and(|policy| (policy.is_cancelled)())
                },
                |reason, poll| {
                    if let Some(policy) = execution.supervision {
                        if last.as_ref().is_none_or(|(prior, at)| {
                            prior != reason || at.elapsed() >= policy.heartbeat_interval
                        }) {
                            (policy.on_heartbeat)(&AgentTaskGateLiveStatus {
                                visibility,
                                reveal_policy,
                                // Gate elapsed starts at spawn; an admission
                                // wait is reported as the wait, never as gate
                                // time (#20227).
                                elapsed_ms: 0,
                                admission_wait: Some(super::GateAdmissionWait {
                                    waiting_for: reason.to_owned(),
                                    next_check_at: chrono::Utc::now() + poll,
                                    cpu_weight: Some(weight.cpus),
                                    weight_source: Some(weight.source),
                                    runner_id: None,
                                    detail: None,
                                    waiting_since: Some(
                                        *waiting_since.get_or_insert_with(chrono::Utc::now),
                                    ),
                                    budget_seconds: Some(
                                        execution.timeout.unwrap_or(policy.timeout).as_secs(),
                                    ),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            })?;
                            last = Some((reason.to_owned(), std::time::Instant::now()));
                        }
                    }
                    Ok(())
                },
                recheck,
                execution
                    .timeout
                    .or_else(|| execution.supervision.map(|policy| policy.timeout)),
            )
        },
    )? {
        admission::Admission::Admitted(permit, wait) => (permit, wait),
        admission::Admission::Redirected(placement) => {
            homeboy_core::log_status!("placement", "{}", placement.reason);
            let mut report = dispatch_lab(placement.runner_id.clone(), command_vec)?;
            report.environment.lab_runner = Some(placement.runner_id);
            report.environment.placement_reason = Some(placement.reason);
            return Ok(report);
        }
        admission::Admission::Cancelled => {
            let mut report = placement::gate_cancelled_before_start_report(
                index,
                command_vec,
                visibility,
                reveal_policy,
                "local_admission",
            );
            report.test_execution_outcome = declared_plan.map(|_| {
                homeboy_engine_primitives::test_execution::TestExecutionOutcome::Cancelled
            });
            return Ok(report);
        }
    };
    let checkout = if replaced_local && declared_lab {
        execution
            .promotion_source
            .map(|source| (source.prepare_local)(gate_environment))
            .transpose()?
    } else {
        None
    };
    let local_cwd = checkout.as_deref().unwrap_or(cwd);
    // The admitted host slot owns a disjoint CPU share; the gate tree is
    // pinned to it so tooling that sizes itself by `nproc` fits the slot.
    let cpus = permit.as_ref().and_then(|permit| permit.cpus());
    // Queue wait never spends the gate's execution budget: the budget starts
    // when the gate process spawns.
    let execution = GateExecution {
        cpus: cpus.as_deref().or(execution.cpus),
        queued: execution.queued + wait,
        ..execution
    };
    let mut timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard(gate_phase_name(None, command, index));
    let result = run_gate_argv_local(
        local_cwd,
        index,
        command_vec,
        command,
        visibility,
        reveal_policy,
        execution,
        gate_environment,
        package_artifacts,
        declared_plan,
    );
    match &result {
        // The enclosing roundtrip or repro stage measures the lookup. A
        // reused verdict is evidence, not a command execution on this run.
        Ok(report)
            if report
                .verdict
                .as_ref()
                .is_some_and(|verdict| verdict.reused) =>
        {
            timing.disarm();
        }
        _ => timing.complete(result.as_ref().map_or(true, |report| {
            matches!(
                report.status,
                AgentTaskGateStatus::Failed
                    | AgentTaskGateStatus::Unavailable
                    | AgentTaskGateStatus::Deferred
            )
        })),
    }
    let mut report = result?;
    if checkout.is_some() {
        report.cwd = Some(AgentTaskGateCwdEvidence {
            requested: cwd.display().to_string(),
            effective: local_cwd.display().to_string(),
        });
    }
    if !wait.is_zero() {
        report.environment.admission_wait_ms = Some(wait.as_millis());
    }
    Ok(report)
}

fn pins_local_gate(command: &str) -> bool {
    let tokens = crate::agent_task::tokenize_command(command);
    tokens.iter().any(|token| token == "--placement=local")
        || tokens
            .windows(2)
            .any(|pair| pair[0] == "--placement" && pair[1] == "local")
}

#[expect(
    clippy::too_many_arguments,
    reason = "admitted runner gates reuse the local process owner without recursively routing"
)]
pub(super) fn run_gate_argv_local(
    cwd: &Path,
    index: usize,
    command_vec: Vec<String>,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    execution: GateExecution<'_>,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
    declared_plan: Option<&homeboy_engine_primitives::test_execution::TestExecutionPlan>,
) -> Result<AgentTaskGateReport> {
    if let Some(base) = component_lint_base(command) {
        let resolved = homeboy_core::git::run_git_output(
            cwd,
            &["cat-file", "-e", &format!("{base}^{{commit}}")],
            "resolve gate base",
        );
        if !resolved.is_ok_and(|output| output.status.success()) {
            let error = Error::invalid_argument(
                "gate.base",
                format!("recorded Cook base {base} is unavailable"),
            );
            return Ok(placement::gate_non_execution_report(
                index,
                command_vec,
                visibility,
                reveal_policy,
                &error,
            ));
        }
    }
    if let Some(base) = &gate_environment.base_ref {
        base.materialize(cwd);
    }
    let revealed = visibility != AgentTaskGateVisibility::Private
        || reveal_policy == AgentTaskGateRevealPolicy::FullEvidence;
    let mut statement_trace = match command_vec.as_slice() {
        [shell, flag, source]
            if declared_plan.is_none() && revealed && shell == "sh" && flag == "-c" =>
        {
            super::shell_failure::StatementTrace::prepare(source)
        }
        _ => None,
    };
    let mut process = Command::new(&command_vec[0]);
    if let Some(trace) = &statement_trace {
        process.args(["-c", &trace.program]);
    } else {
        process.args(&command_vec[1..]);
    }
    process
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (gate_environment, package_artifacts) =
        validate_package_artifacts(cwd, gate_environment, package_artifacts)?;
    let mut selected_environment =
        selected_gate_environment(&gate_environment, execution.runtime_tmpdir)?;
    selected_environment.report.package_artifacts = package_artifacts;
    selected_environment.apply(&mut process);
    if let Some(cpus) = execution.cpus {
        homeboy_core::lab_capacity::pin_command(&mut process, cpus);
    }
    apply_gate_timeouts(
        &mut process,
        gate_environment.mode,
        command,
        execution.timeout,
        declared_plan,
        execution.supervision.is_some(),
    );
    if execution.supervision.is_some()
        && !homeboy_core::engine::command::supports_process_tree_isolation()
    {
        return Err(Error::validation_invalid_argument(
            "gate_supervision",
            "durable gate cancellation requires Unix process-group isolation on this host",
            None,
            None,
        ));
    }
    let verdict = verdict::GateVerdict::prepare(
        cwd,
        &process,
        &gate_environment,
        &selected_environment.report,
        declared_plan,
        statement_trace.as_ref().map(|_| command_vec.as_slice()),
        execution
            .promotion_source
            .and_then(|source| match source.candidate {
                crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } => {
                    Some(fingerprint.tree.as_str())
                }
                _ => None,
            }),
    );
    if let Some(report) = verdict
        .as_ref()
        .and_then(|verdict| verdict.passed(index, visibility, reveal_policy))
    {
        return Ok(report);
    }
    selected_environment.report.phase_name = Some(gate_phase_name(None, command, index));
    selected_environment.report.host_pressure_start = Some(telemetry::host_pressure());
    let verdict_started = Instant::now();
    let component = resolve_gate_component(&gate_environment, cwd);
    let foreground = homeboy_core::foreground_wait::current();
    let cancelled = || {
        execution
            .supervision
            .is_some_and(|policy| (policy.is_cancelled)())
            || foreground
                .as_ref()
                .is_some_and(|scope| scope.stop_requested().is_some())
    };
    let pin_failure = match selected_environment.configure_component_inputs(
        component.as_ref(),
        cwd,
        std::slice::from_ref(&command_vec),
        &cancelled,
    ) {
        Ok(failure) => failure,
        Err(error) if error.details["gate_disposition"] == "cancelled" => {
            return Ok(placement::gate_cancelled_before_start_report(
                index,
                command_vec,
                visibility,
                reveal_policy,
                "extension_provisioning",
            ));
        }
        Err(error) => return Err(error),
    };
    if let Some(error) = pin_failure {
        let message = error.message;
        let evidence = AgentTaskGateFailureEvidence {
            classification: AgentTaskGateFailureClassification::Environment,
            summary: message.clone(),
            command: command.to_string(),
            exit_code: 2,
            stdout_tail: String::new(),
            stderr_tail: message.clone(),
            failed_tests: Vec::new(),
            agent_feedback: "Preserve the candidate and re-gate after provisioning the extension."
                .into(),
            diagnostics: Vec::new(),
        };
        return Ok(AgentTaskGateReport::new(
            format!("gate-{index}"),
            command_vec,
            2,
            "",
            message,
            Some(evidence),
            visibility,
            reveal_policy,
            selected_environment.report.clone(),
        ));
    }
    let materialized = execution.materialized_workspace.and_then(|root| {
        let relative = cwd.strip_prefix(root).ok()?;
        // Do not move a checkout if its gate subdirectory is a symlink.
        let physical_root = root.canonicalize().ok()?;
        let physical_cwd = cwd.canonicalize().ok()?;
        (physical_root.join(relative) == physical_cwd).then_some((root, relative))
    });
    selected_environment.configure_cargo_target(
        component.as_ref(),
        cwd,
        gate_environment.shared_cargo_target,
        &command_vec,
        materialized.map(|(root, _)| root),
    )?;
    selected_environment.configure_rust_cache(cwd)?;
    // Do not clear again: the gate's nested deadlines are already applied.
    process.envs(&selected_environment.values);
    if let Some((_, relative)) = materialized {
        if let Some(source) = selected_environment
            ._cargo_target
            .as_ref()
            .and_then(|target| target.gate_source_dir())
        {
            let command_cwd = source.join(relative);
            process.current_dir(&command_cwd).env("PWD", &command_cwd);
        }
    }
    process.env("HOMEBOY_GATE_ARTIFACT_HANDOFF", "1");
    // Every deterministic gate is contained the same way regardless of
    // whether the caller supervises it: the gate spawns build/test tooling
    // (`cargo test -p ... --lib` and friends) that outlives a plain
    // `Command::spawn`. Without a process group of its own and a controller-
    // death guard, killing the agent process that is running this gate
    // (operator `kill -9`, OOM, supervisor teardown) leaves that tooling
    // reparented to init and holding the shared cargo build/artifact lock
    // indefinitely (#13649).
    let mut containment = AgentTaskProcessContainment::prepare(&mut process).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("contain deterministic gate {command}")),
        )
    })?;
    execution_start::check_fresh_dispatch()?;
    execution_start::before_command_start()?;
    let resources_before = telemetry::children();
    let child = process.spawn().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("run deterministic gate {command}")),
        )
    })?;
    if let Err(error) = containment.attach(child) {
        return Err(Error::internal_io(
            error.to_string(),
            Some(format!("guard deterministic gate {command}")),
        ));
    }
    let process_group = containment.leader_pid().expect("attached gate owner");
    let execution_identity = containment
        .owner_mut()
        .expect("attached gate owner")
        .identity();
    // The wall-clock budget starts here, at spawn. Queue, admission, lock,
    // and setup waits before this point never consume it (#19792).
    let spawned = Instant::now();
    let timeout = declared_plan
        .map(|plan| plan.suite_timeout())
        .or(execution.timeout);
    // Read markers from both streams before bounded capture drops old output.
    let phase_collector = Arc::new(std::sync::Mutex::new(
        super::phases::GatePhaseCollector::default(),
    ));
    // The supervisor returns a byte-bounded tail. Keep a small prefix while
    // draining each pipe so a budget stop can report where the gate started,
    // without changing live heartbeats or the output of completed gates.
    let output_heads = Arc::new(std::sync::Mutex::new(GateOutputHeads::default()));
    let stream_observer: homeboy_engine_primitives::command::StreamChunkObserver = {
        let phase_collector = Arc::clone(&phase_collector);
        let output_heads = Arc::clone(&output_heads);
        Arc::new(move |chunk: &[u8], is_stderr: bool| {
            if let Ok(mut heads) = output_heads.lock() {
                heads.observe(chunk, is_stderr);
            }
            if let Ok(mut collector) = phase_collector.lock() {
                collector.push(chunk, is_stderr);
            }
        })
    };
    let (mut output, termination, progress_instrumented, cleanup_warning) = {
        let supervision = execution.supervision;
        if let Some(supervision) = supervision {
            if let Err(error) = (supervision.on_spawn)(process_group, command) {
                if let Err(cleanup_error) = containment.terminate_live() {
                    return Err(Error::internal_io(
                        format!(
                            "durable gate registration failed ({error}); failed to terminate and reap its child: {cleanup_error}"
                        ),
                        Some(format!("supervise deterministic gate {command}")),
                    ));
                }
                return Err(error);
            }
        }
        let supervised =
            homeboy_core::engine::command::wait_with_bounded_output_supervised_with_progress_owned(
                containment.owner_mut().expect("attached gate owner"),
                GATE_CAPTURE_LIMIT_BYTES,
                timeout.unwrap_or(Duration::MAX),
                supervision
                    .map(|supervision| supervision.no_progress_timeout)
                    .filter(|limit| !limit.is_zero()),
                supervision
                    .map(|supervision| supervision.heartbeat_interval)
                    .unwrap_or(Duration::from_secs(5)),
                Some(stream_observer),
                || supervision.is_some_and(|supervision| (supervision.is_cancelled)()),
                |heartbeat| {
                    let Some(supervision) = supervision else {
                        return Ok(());
                    };
                    // Durable status must never become a private-gate output channel.
                    let live_status = AgentTaskGateLiveStatus {
                        command_started: true,
                        visibility,
                        reveal_policy,
                        admission_wait: None,
                        preparation_step: None,
                        elapsed_ms: heartbeat.elapsed.as_millis(),
                        queued_ms: Some(execution.queued.as_millis()),
                        runner_job_id: None,
                        lab_run_id: None,
                        last_progress_ms_ago: heartbeat
                            .last_progress_elapsed
                            .map(|elapsed| elapsed.as_millis()),
                        progress: heartbeat.progress,
                        output_tail: if visibility == AgentTaskGateVisibility::Private {
                            "private gate output withheld".to_string()
                        } else {
                            heartbeat.output_tail
                        },
                    };
                    (supervision.on_heartbeat)(&live_status).map_err(|error| {
                        std::io::Error::other(format!(
                            "persist deterministic gate heartbeat: {error}"
                        ))
                    })
                },
            )
            .map_err(|error| {
                Error::internal_io(
                    format!(
                        "{error}; execution owner wait_pid={}, root_pid={}, root_pgid={:?}",
                        execution_identity.wait_pid,
                        execution_identity.root_pid,
                        execution_identity.root_pgid,
                    ),
                    Some(format!("supervise deterministic gate {command}")),
                )
            })?;
        (
            supervised.output,
            supervised.termination,
            supervised.progress_instrumented,
            supervised.cleanup_warning,
        )
    };
    // The wait loops above already reap survivors once they observe the
    // leader exit; this is the belt-and-suspenders reap for every remaining
    // return path (including the ones below that can still error out before
    // the report is built).
    let reaped = containment.reap_after_exit().is_ok();
    let executed = spawned.elapsed();
    let host_pressure_end = telemetry::host_pressure();
    if execution.baseline_timeout_diagnostic
        && termination == SupervisedCommandTermination::TimedOut
    {
        output.stderr.extend_from_slice(
            format!(
                "\nbaseline gate exceeded {} ms and was cancelled",
                timeout.expect("bounded baseline gate").as_millis()
            )
            .as_bytes(),
        );
    }
    let termination = match termination {
        SupervisedCommandTermination::Completed => AgentTaskGateTermination::Completed,
        SupervisedCommandTermination::Cancelled => AgentTaskGateTermination::Cancelled,
        SupervisedCommandTermination::TimedOut => AgentTaskGateTermination::TimedOut,
        SupervisedCommandTermination::NoProgress => AgentTaskGateTermination::NoProgress,
    };
    let runner_exit_code = match termination {
        AgentTaskGateTermination::TimedOut => 124,
        AgentTaskGateTermination::NoProgress => 125,
        _ => output.status.code().unwrap_or(1),
    };
    let output_heads = if matches!(
        termination,
        AgentTaskGateTermination::TimedOut | AgentTaskGateTermination::NoProgress
    ) {
        output_heads.lock().ok()
    } else {
        None
    };
    let (mut stdout, mut stderr) = match output_heads {
        Some(heads) => (
            stopped_gate_output(&heads.stdout, &output.stdout, &mut output.capture.stdout),
            stopped_gate_output(&heads.stderr, &output.stderr, &mut output.capture.stderr),
        ),
        None => (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ),
    };
    // Only a run that completed and failed has a verdict to declare final.
    let declared_final = termination == AgentTaskGateTermination::Completed
        && runner_exit_code != 0
        && (super::phases::take_final_verdict(&mut stdout)
            | super::phases::take_final_verdict(&mut stderr));
    // Declared adapters own their typed result. Legacy shell gates retain the
    // historical Cargo-output projection for compatibility.
    let test_result = declared_plan
        .is_none()
        .then(|| cargo_test_result(command, runner_exit_code, &stdout, &stderr))
        .flatten();
    let cargo_selection = declared_plan
        .is_none()
        .then(|| {
            cargo_selection(
                command,
                &command_vec,
                &stdout,
                &stderr,
                test_result.as_ref(),
            )
        })
        .flatten();
    let exit_code = effective_gate_exit_code(runner_exit_code, cargo_selection.as_ref());
    let failure_evidence = (exit_code != 0).then(|| {
        gate_budget_failure_evidence(
            command,
            exit_code,
            &stdout,
            &stderr,
            termination,
            progress_instrumented,
            if termination == AgentTaskGateTermination::NoProgress {
                execution
                    .supervision
                    .map(|supervision| supervision.no_progress_timeout)
            } else {
                timeout
            },
            &GateBudgetTiming {
                executed,
                queued: execution.queued,
                host_pressure: &host_pressure_end,
            },
        )
        .unwrap_or_else(|| {
            let mut evidence = gate_failure_evidence(
                command,
                exit_code,
                &stdout,
                &stderr,
                cargo_selection.as_ref(),
            );
            if let Some(diagnostic) = failure_evidence::homeboy_gate_diagnostic(&stdout, &stderr)
                .and_then(|diagnostic| {
                    missing_extension_diagnostic(
                        &diagnostic,
                        &selected_environment.report.unprovisioned_extensions,
                    )
                })
            {
                evidence.summary.push_str("; ");
                evidence.summary.push_str(&diagnostic);
            }
            evidence
        })
    });

    selected_environment.report.resources =
        telemetry::delta(resources_before, telemetry::children()).map(|resources| {
            telemetry::GateResources {
                wall_ms: u64::try_from(executed.as_millis()).unwrap_or(u64::MAX),
                ..resources
            }
        });
    selected_environment.report.host_pressure_end = Some(host_pressure_end);
    let cargo_target_phase = selected_environment.finish_cargo_target(
        termination == AgentTaskGateTermination::Completed && cleanup_warning.is_none(),
        reaped && cleanup_warning.is_none(),
    )?;
    let bench_compare = homeboy_core::extension::workload::corpus::is_cook_gate_command(command)
        .then(|| {
            homeboy_core::extension::workload::corpus::parse_gate_evidence(&stderr)
                .or_else(|| homeboy_core::extension::workload::corpus::parse_gate_evidence(&stdout))
        })
        .flatten();
    let failing_statement = if termination == AgentTaskGateTermination::Completed
        && output.status.code().is_some_and(|code| code != 0)
    {
        statement_trace
            .as_mut()
            .and_then(|trace| trace.failing_statement(&command_vec[2]))
    } else {
        None
    };
    let mut report = AgentTaskGateReport::new(
        format!("gate-{index}"),
        command_vec,
        exit_code,
        stdout,
        stderr,
        failure_evidence,
        visibility,
        reveal_policy,
        selected_environment.report,
    );
    report.failing_statement = failing_statement;
    report.test_result = test_result;
    report.cargo_selection = cargo_selection;
    report.bench_compare = bench_compare;
    report.termination = termination;
    if termination == AgentTaskGateTermination::TimedOut {
        if let Some(limit) = timeout {
            let source = if declared_plan.is_some() {
                GateTimeoutSource::TestPlan
            } else {
                gate_environment.timeout_source.unwrap_or_default()
            };
            report.timeout = Some(GateTimeoutEvidence::new(limit, source, executed));
        }
    }
    if let Ok(mut collector) = phase_collector.lock() {
        let zero_tests = [&report.stderr, &report.stdout].into_iter().any(|text| {
            super::test_evidence::adapter_test_results(text.lines())
                .is_some_and(|counts| counts.total == 0)
        });
        if visibility != AgentTaskGateVisibility::Private && exit_code == 0 && !zero_tests {
            report.test_artifacts = std::mem::take(&mut collector.artifacts)
                .into_iter()
                .filter(super::phases::GateTestArtifact::is_outcome)
                .collect();
        }
        if (exit_code != 0 || zero_tests) && visibility != AgentTaskGateVisibility::Private {
            report.test_artifacts = std::mem::take(&mut collector.artifacts);
            let diagnostics = report
                .test_artifacts
                .iter()
                .flat_map(|artifact| artifact.diagnosis_summary())
                .take(20)
                .collect::<Vec<_>>()
                .join("\n");
            if !diagnostics.is_empty() && termination == AgentTaskGateTermination::Completed {
                report.stderr = format!("{diagnostics}\n{}", report.stderr);
                report.failure_evidence = Some(gate_failure_evidence(
                    command,
                    exit_code,
                    &diagnostics,
                    &report.stderr,
                    report.cargo_selection.as_ref(),
                ));
            }
        }
        if report.status == AgentTaskGateStatus::Failed
            && termination == AgentTaskGateTermination::Completed
            && report
                .test_artifacts
                .iter()
                .any(super::phases::GateTestArtifact::diagnoses_infrastructure)
        {
            if let Some(evidence) = &mut report.failure_evidence {
                evidence.classification = AgentTaskGateFailureClassification::Environment;
                evidence.agent_feedback = "The test harness did not execute tests. Repair the environment and re-gate the preserved candidate.".into();
            }
        }
        report.phases = collector.finish();
    }
    report.phases.extend(cargo_target_phase);
    if let (Some(timeout), Some(evidence)) = (&report.timeout, &mut report.failure_evidence) {
        let diagnosis = timeout.diagnosis();
        evidence.summary.push_str(&format!("; {diagnosis}"));
        evidence.agent_feedback.push_str(&format!(" {diagnosis}"));
    }
    // A failure Homeboy would not re-run anyway (a lost environment, a broken
    // declaration) is not the command's verdict, whatever it declared.
    report.verdict_final = declared_final && report.reruns_on_failure();
    report.cleanup_warning = cleanup_warning;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        report.signal = output.status.signal();
    }
    use homeboy_engine_primitives::test_execution::TestExecutionOutcome;
    report.test_execution_outcome =
        if termination == AgentTaskGateTermination::Completed && exit_code == 0 {
            report
                .test_evidence()
                .outcome
                .or_else(|| declared_plan.map(|_| TestExecutionOutcome::Passed))
        } else {
            declared_plan.map(|_| match termination {
                AgentTaskGateTermination::Completed => TestExecutionOutcome::Failed,
                AgentTaskGateTermination::TimedOut | AgentTaskGateTermination::NoProgress => {
                    TestExecutionOutcome::TimedOut
                }
                AgentTaskGateTermination::Cancelled => TestExecutionOutcome::Cancelled,
            })
        };
    report.capture = AgentTaskGateCapture {
        stdout: output.capture.stdout,
        stderr: output.capture.stderr,
    };
    if let Some(verdict) = verdict {
        verdict.record(cwd, &mut report, verdict_started.elapsed());
    }
    Ok(report)
}

#[derive(Default)]
struct GateOutputHeads {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl GateOutputHeads {
    fn observe(&mut self, chunk: &[u8], is_stderr: bool) {
        const HEAD_LIMIT: usize = GATE_CAPTURE_LIMIT_BYTES / 4;
        let head = if is_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        let keep = chunk.len().min(HEAD_LIMIT - head.len());
        head.extend_from_slice(&chunk[..keep]);
    }
}

fn stopped_gate_output(head: &[u8], tail: &[u8], capture: &mut CaptureMetadata) -> String {
    if !capture.truncated || head.is_empty() {
        return String::from_utf8_lossy(tail).into_owned();
    }
    // Leave room for a marker at the seam. Metadata counts raw stream bytes,
    // not the inserted marker or any diagnostic appended after capture.
    let marker_bytes = 1 + TRUNCATED.len();
    let tail_start = head.len() + marker_bytes;
    capture.bytes_retained -= marker_bytes;
    capture.bytes_truncated += marker_bytes as u64;
    format!(
        "{}\n{TRUNCATED}{}",
        String::from_utf8_lossy(head),
        String::from_utf8_lossy(&tail[tail_start..]),
    )
}

/// Run a comparison gate with a hard wall-clock limit. The bounded path keeps
/// candidate adoption inspectable instead of allowing a known-red baseline to
/// consume an unbounded second broad-suite run.
#[expect(
    clippy::too_many_arguments,
    reason = "legacy gate provider entrypoint preserves mixed-version callers"
)]
pub(crate) fn run_gate_command_with_timeout(
    cwd: &Path,
    index: usize,
    command: &str,
    visibility: AgentTaskGateVisibility,
    reveal_policy: AgentTaskGateRevealPolicy,
    runtime_tmpdir: &Path,
    timeout: Duration,
    gate_environment: &AgentTaskGateEnvironmentPolicy,
    package_artifacts: &[AgentTaskGatePackageArtifactRequirement],
) -> Result<AgentTaskGateReport> {
    let supervision = crate::agent_task_promotion::active_gate_supervision();
    run_gate_argv(
        cwd,
        index,
        legacy_gate_argv(command),
        command,
        visibility,
        reveal_policy,
        GateExecution {
            promotion_source: None,
            materialized_workspace: None,
            runtime_tmpdir: Some(runtime_tmpdir),
            timeout: Some(timeout),
            supervision: supervision.as_deref(),
            baseline_timeout_diagnostic: true,
            cpus: None,
            queued: Duration::ZERO,
        },
        gate_environment,
        package_artifacts,
        None,
    )
    .map(|mut report| {
        report.invocation = Some(AgentTaskGateInvocation::LegacyShell {
            command: command.to_string(),
            shell: LegacyGateShell::NonInteractive,
        });
        report
    })
}
