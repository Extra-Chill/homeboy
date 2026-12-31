//! Cook repro gates (#17653).
//!
//! A repro gate must fail on the Cook's pinned base and pass on the
//! candidate. The base run overlaps the first agent attempt, but must finish
//! before candidate verification. Without a repro, green
//! gates only show the candidate did not break them, not that it fixed the
//! issue. Cook runs each repro against a detached checkout of the base using
//! the same gate runner and placement as its candidate gates, records the
//! result on the initial run, and stops with `repro_passes_on_base` when a
//! repro does not reproduce the issue. Each repro also runs as a visible
//! candidate gate, and the review dossier records whether it proved the fix.

use std::{ops::ControlFlow, sync::Arc};

use serde::{Deserialize, Serialize};

use super::cook::{AgentTaskCookReport, CookReportInput, CookRequest, CookStores};
use super::cook_pre_execution::{
    pre_execution_failure_report, with_pre_execution_phase, PreExecutionFailureDetails,
};
use crate::agent_task_gate::lint_scope::COOK_BASE_SHA_PLACEHOLDER;
use crate::agent_task_gate::{
    run_gate_command_with_timeout, AgentTaskGateReport, AgentTaskGateRevealPolicy,
    AgentTaskGateStatus, AgentTaskGateVisibility,
};
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_review_dossier::AgentTaskReviewRepro;
use crate::agent_task_service::AgentTaskRunResult;
use crate::agent_task_timeout::{capture_cook_deadline, expired_cook_deadline};
use homeboy_core::cook_status::{CookDisposition, CookStatus};
use homeboy_core::observation::store::coordination::{
    ExpectedRevision, RecordOutcome, RecordWrite,
};
use homeboy_core::{Error, Result};

const COOK_REPRO_BASE_SCHEMA: &str = "homeboy/agent-task-cook-repro-base/v1";

/// The typed Cook outcome for a repro that passes on its base.
pub(crate) const REPRO_PASSES_ON_BASE: &str = "repro_passes_on_base";

/// Durable evidence of each repro gate's run against the pinned base.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CookReproBaseEvidence {
    pub schema: String,
    pub base_sha: String,
    pub results: Vec<CookReproBaseResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CookReproBaseResult {
    pub command: String,
    pub exit_code: i32,
    pub status: AgentTaskGateStatus,
    /// True when the repro failed on base, i.e. it reproduces the issue.
    pub failed_on_base: bool,
    /// The full gate report from the shared gate runner.
    pub gate: AgentTaskGateReport,
}

impl CookReproBaseEvidence {
    /// Every declared repro failed on base.
    pub fn reproduces(&self) -> bool {
        !self.results.is_empty() && self.results.iter().all(|result| result.failed_on_base)
    }

    /// The repro commands that passed on base and so do not reproduce the issue.
    pub fn passing_on_base(&self) -> Vec<&str> {
        self.results
            .iter()
            .filter(|result| !result.failed_on_base)
            .map(|result| result.command.as_str())
            .collect()
    }
}

pub(super) const REPRO_BASE_CHECK: &str = "repro_base_check";

type CookReport = AgentTaskRunResult<AgentTaskCookReport>;

/// A worker owned by the dispatching controller. Joining explicitly lets dispatch
/// run on the controller's existing stack without a scoped dispatch callback.
pub(super) struct BaseReproWorker(Option<std::thread::JoinHandle<Result<BaseReproOutcome>>>);

impl Drop for BaseReproWorker {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let _ = worker.join();
        }
    }
}

impl BaseReproWorker {
    pub(super) fn finish(
        mut self,
        stores: CookStores<'_>,
        options: &CookRequest,
        run_id: &str,
    ) -> Result<Option<CookReport>> {
        self.0
            .take()
            .expect("base repro worker")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?
            .finish(stores, options, run_id)
    }
}

/// Provider evidence alone does not prove the repro ran. A recorded result
/// short-circuits the worker even when resuming an already executed attempt.
pub(super) fn start_base_repro(
    stores: CookStores<'_>,
    options: &CookRequest,
    run_id: &str,
) -> Result<ControlFlow<Box<CookReport>, Option<BaseReproWorker>>> {
    if options.gates.repro.is_empty() {
        return Ok(ControlFlow::Continue(None));
    }
    let check = BaseReproCheck::new(stores.lifecycle, options, run_id, false);
    if let Some(evidence) =
        recorded_repro_base_evidence(stores.lifecycle, &options.identity.cook_id)
    {
        if evidence.reproduces() {
            return Ok(ControlFlow::Continue(None));
        }
        // A previous controller may have stopped after recording a passing
        // repro but before cancelling the attempt. Do not dispatch it again.
        let report = check
            .decide(Ok(evidence))?
            .finish(stores, options, run_id)?;
        return Ok(ControlFlow::Break(Box::new(
            report.expect("non-reproducing result"),
        )));
    }
    let options = Box::new(options.clone());
    let worker = std::thread::Builder::new()
        .spawn(homeboy_core::observation::phase_context::inherit(
            move || check.run(&options),
        ))
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("start Cook base repro check".to_owned()),
            )
        })?;
    Ok(ControlFlow::Continue(Some(BaseReproWorker(Some(worker)))))
}

/// Adoption has no concurrent provider to cancel or join.
pub(super) fn check_base_repro_for_adoption(
    stores: CookStores<'_>,
    options: &CookRequest,
    run_id: &str,
) -> Result<Option<CookReport>> {
    if options.gates.repro.is_empty() {
        return Ok(None);
    }
    let check = BaseReproCheck::new(stores.lifecycle, options, run_id, true);
    match recorded_repro_base_evidence(stores.lifecycle, &options.identity.cook_id) {
        Some(evidence) if evidence.reproduces() => return Ok(None),
        Some(evidence) => check.decide(Ok(evidence)),
        None => check.run(options),
    }?
    .finish(stores, options, run_id)
}

#[derive(Clone)]
struct BaseReproCheck {
    store: AgentTaskLifecycleStore,
    cook_id: String,
    run_id: String,
    adopting: bool,
    foreground: Option<Arc<homeboy_core::foreground_wait::ForegroundWait>>,
    deadline: crate::agent_task_timeout::PropagatedCookDeadline,
}

impl BaseReproCheck {
    fn new(
        store: &AgentTaskLifecycleStore,
        options: &CookRequest,
        run_id: &str,
        adopting: bool,
    ) -> Self {
        Self {
            store: store.clone(),
            cook_id: options.identity.cook_id.clone(),
            run_id: run_id.to_owned(),
            adopting,
            foreground: homeboy_core::foreground_wait::current(),
            deadline: capture_cook_deadline(),
        }
    }

    fn cancelled(&self) -> bool {
        self.foreground
            .as_ref()
            .is_some_and(|scope| scope.stop_requested().is_some())
            || if self.adopting {
                self.store
                    .candidate_adoption_cancel_requested(&self.run_id)
                    .unwrap_or(false)
            } else {
                super::cook_spine::provider_lookup_cancelled(
                    &self.store,
                    &self.cook_id,
                    &self.run_id,
                )
            }
    }

    fn run(&self, options: &CookRequest) -> Result<BaseReproOutcome> {
        self.deadline.bind(|| {
            let check = self.clone();
            let stopped = Arc::new(move || {
                check
                    .deadline
                    .deadline()
                    .is_some_and(|limit| limit.is_expired())
                    || check.cancelled()
            });
            let run = || {
                let base_sha =
                    super::cook_workspace::pinned_cook_base_sha(options).ok_or_else(|| {
                        Error::invalid_argument(
                            "repro",
                            "--repro needs a pinned Cook base to run against",
                        )
                    })?;
                let evidence = run_repro_on_base(options, &base_sha, stopped.clone())?;
                if !stopped() {
                    record_repro_base_evidence(&self.store, &self.cook_id, &evidence)?;
                }
                Ok(evidence)
            };
            // Phase spans go to observations, and the gate uses no-op progress
            // callbacks. Neither writes to the attempt's lifecycle revision.
            let evidence = match self.store.open_observation_initialized() {
                Ok(store) => store.phase_timer(&self.run_id).time(REPRO_BASE_SPAN, run),
                Err(error) => Err(error),
            };
            self.decide(evidence)
        })
    }

    fn decide(&self, result: Result<CookReproBaseEvidence>) -> Result<BaseReproOutcome> {
        let (evidence, stop) = if self.cancelled() {
            (None, Some(BaseReproStop::Cancelled))
        } else if let Some(deadline) = expired_cook_deadline() {
            (None, Some(BaseReproStop::Deadline(deadline)))
        } else {
            match result {
                Ok(evidence) => {
                    let stop = (!evidence.reproduces()).then(|| {
                        BaseReproStop::PassesOnBase(repro_passes_on_base_stop_reason(&evidence))
                    });
                    (Some(evidence), stop)
                }
                Err(error) => (
                    None,
                    Some(BaseReproStop::Failed(with_pre_execution_phase(
                        error,
                        REPRO_BASE_CHECK,
                    ))),
                ),
            }
        };
        // Cancellation is the only lifecycle write allowed on the worker.
        if let Some(stop) = &stop {
            if !self.adopting {
                cancel_attempt(&self.store, &self.run_id, stop.reason())?;
            }
        }
        Ok(BaseReproOutcome { evidence, stop })
    }
}

struct BaseReproOutcome {
    evidence: Option<CookReproBaseEvidence>,
    stop: Option<BaseReproStop>,
}

enum BaseReproStop {
    Cancelled,
    Deadline(crate::agent_task_timeout::CookDeadline),
    PassesOnBase(String),
    Failed(Error),
}

impl BaseReproStop {
    fn reason(&self) -> &str {
        match self {
            Self::Cancelled => "Cook cancelled during the repro base check",
            Self::Deadline(_) => "Cook deadline expired during the repro base check",
            Self::PassesOnBase(reason) => reason,
            Self::Failed(error) => &error.message,
        }
    }
}

impl BaseReproOutcome {
    fn finish(
        self,
        stores: CookStores<'_>,
        options: &CookRequest,
        run_id: &str,
    ) -> Result<Option<CookReport>> {
        if let Some(evidence) = self.evidence {
            stores.lifecycle.advance_cook_baseline(run_id, |baseline| {
                baseline.repro_base = Some(evidence.clone());
            })?;
        }
        let Some(stop) = self.stop else {
            return Ok(None);
        };
        let cook_id = options.identity.cook_id.clone();
        let status = match &stop {
            BaseReproStop::Deadline(deadline) => {
                return Ok(Some(super::cook_admission::cook_deadline_report(
                    stores,
                    cook_id,
                    Vec::new(),
                    run_id,
                    deadline,
                    "the repro base check finished",
                )))
            }
            BaseReproStop::Failed(_) => {
                let BaseReproStop::Failed(error) = stop else {
                    unreachable!()
                };
                crate::agent_task_lifecycle::record_cook_controller_failure_in_store(
                    stores.lifecycle,
                    run_id,
                    &super::cook_gate_setup::bounded_error_diagnostic(&error),
                )?;
                return Ok(Some(pre_execution_failure_report(
                    stores,
                    cook_id,
                    Vec::new(),
                    PreExecutionFailureDetails {
                        retryable: crate::agent_task_lifecycle::pre_execution_failure_is_retryable(
                            &error,
                        ),
                        error_code: error.code.as_str().to_string(),
                        phase: Some(REPRO_BASE_CHECK.to_owned()),
                        classification: serde_json::to_value(
                            crate::agent_task_lifecycle::pre_execution_failure_classification(
                                &error,
                            ),
                        )?
                        .as_str()
                        .map(str::to_owned),
                        detail: None,
                    },
                    error,
                    Some(run_id),
                )));
            }
            BaseReproStop::Cancelled => CookStatus::Cancelled,
            BaseReproStop::PassesOnBase(_) => CookStatus::ReproPassesOnBase,
        };
        let mut report = stores.report(CookReportInput {
            cook_id,
            status,
            disposition: CookDisposition::Terminal,
            attempts: Vec::new(),
            finalization: None,
            stop_reason: Some(stop.reason().to_owned()),
            exit_code: 1,
            invocation_latest_run_id: Some(run_id),
        });
        if status == CookStatus::ReproPassesOnBase {
            report.value.terminal_phase = Some(REPRO_BASE_CHECK.to_owned());
            report.value.terminal_failure_classification = Some(REPRO_PASSES_ON_BASE.to_owned());
        }
        Ok(Some(report))
    }
}

const REPRO_BASE_SPAN: &str = "stage.repro_base_check";

fn cancel_attempt(store: &AgentTaskLifecycleStore, run_id: &str, reason: &str) -> Result<()> {
    use crate::agent_task_lifecycle::{
        cancel_exact_run_in_store, is_already_terminal_cancel_error,
    };
    match cancel_exact_run_in_store(
        store,
        run_id,
        Some(reason),
        Some(serde_json::json!({
            "actor": "controller", "cause": REPRO_BASE_CHECK, "reason": reason,
        })),
    ) {
        Ok(_) => Ok(()),
        Err(error) if is_already_terminal_cancel_error(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Run every declared repro gate against a detached checkout of `base_sha`.
fn run_repro_on_base(
    options: &CookRequest,
    base_sha: &str,
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<CookReproBaseEvidence> {
    let repository_root = options
        .workspace
        .source_worktree_path
        .clone()
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "repro",
                "--repro needs a controller-local source checkout to run against the Cook base",
                Some(options.workspace.to_worktree.clone()),
                None,
            )
        })?;
    // Same gate policy and placement the candidate gates use.
    let gates = super::cook_recipe::admitted_gate_policy(options)?;
    let mut environment = gates.gate_environment.clone();
    if environment.admitted_component_id.is_none() {
        environment.admitted_component_id =
            super::cook::cook_repository_identity_component_id(&options.identity.initial_plan);
    }
    let bound_repro: Vec<_> = gates
        .repro
        .iter()
        .map(|command| command.replace(COOK_BASE_SHA_PLACEHOLDER, base_sha))
        .collect();
    let results = crate::agent_task_promotion::with_gate_supervision(
        crate::agent_task_gate::GateSupervision {
            is_cancelled,
            ..gates.declared_supervision()
        },
        || {
            with_detached_base_checkout(&repository_root, base_sha, |base_workspace| {
                hydrate_base_workspace(
                    base_workspace,
                    &environment,
                    &bound_repro,
                    gates.gate_timeout(),
                )?;
                gates
                        .repro
                        .iter()
                        .zip(&bound_repro)
                        .enumerate()
                        .map(|(index, (declared_command, bound_command))| {
                            let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
                            let gate = (|| {
                                let runtime =
                                    homeboy_core::engine::invocation::InvocationGuard::acquire(
                                        &run_dir,
                                        &homeboy_core::engine::invocation::InvocationRequirements::default(),
                                    )?;
                                run_gate_command_with_timeout(
                                    base_workspace,
                                    index + 1,
                                    bound_command,
                                    AgentTaskGateVisibility::Visible,
                                    AgentTaskGateRevealPolicy::FullEvidence,
                                    &runtime.context().tmp_dir,
                                    gates.gate_timeout(),
                                    &environment,
                                    &gates.gate_package_artifacts,
                                )
                            })();
                            run_dir.finish(gate.is_ok());
                            repro_base_result(declared_command, gate?)
                        })
                        .collect::<Result<Vec<_>>>()
            })
        },
    )?;
    Ok(CookReproBaseEvidence {
        schema: COOK_REPRO_BASE_SCHEMA.to_string(),
        base_sha: base_sha.to_string(),
        results,
    })
}

/// A repro proves the issue only by running: a pass means it does not
/// reproduce, a failure means it does. A gate that produced no evidence
/// (unavailable runner, deferred placement, skipped) is an infrastructure
/// failure that names its cause, never a pass on base.
fn repro_base_result(command: &str, gate: AgentTaskGateReport) -> Result<CookReproBaseResult> {
    if let Some(error) = gate.lab_dependency_hydration_error() {
        return Err(error);
    }
    let failed_on_base = match gate.status {
        AgentTaskGateStatus::Failed
            if gate.termination == crate::agent_task_gate::AgentTaskGateTermination::Completed
                && !gate.environment_unavailable() =>
        {
            true
        }
        AgentTaskGateStatus::Succeeded => false,
        status => {
            return Err(Error::internal_unexpected(format!(
                "repro `{command}` did not run on base (gate {status:?}): {}",
                gate.stderr.trim()
            )))
        }
    };
    Ok(CookReproBaseResult {
        command: command.to_string(),
        exit_code: gate.exit_code,
        status: gate.status,
        failed_on_base,
        gate,
    })
}

/// Durable per-Cook evidence store, so the record survives attempt dispatch.
const COOK_REPRO_BASE_RECORDS: &str = "cook-repro-base-v1";

/// Record the base repro result on the Cook, independently of dispatch.
fn record_repro_base_evidence(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    evidence: &CookReproBaseEvidence,
) -> Result<()> {
    let payload = serde_json::to_value(evidence).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize Cook repro base evidence".to_string()),
        )
    })?;
    let store = lifecycle_store.open_observation_initialized()?;
    let expected = match store.coordination_record(COOK_REPRO_BASE_RECORDS, cook_id)? {
        Some(record) => ExpectedRevision::Revision(record.revision),
        None => ExpectedRevision::Absent,
    };
    let state = if evidence.reproduces() {
        "reproduces"
    } else {
        REPRO_PASSES_ON_BASE
    };
    if let RecordOutcome::Conflict { .. } = store.put_coordination_record(
        COOK_REPRO_BASE_RECORDS,
        cook_id,
        expected,
        RecordWrite {
            state,
            payload: &payload,
            expires_at_ms: None,
        },
    )? {
        return Err(Error::internal_unexpected(format!(
            "Cook {cook_id} repro base evidence changed concurrently"
        )));
    }
    Ok(())
}

pub(crate) fn recorded_repro_base_evidence(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<CookReproBaseEvidence> {
    let record = lifecycle_store
        .open_observation_initialized()
        .ok()?
        .coordination_record(COOK_REPRO_BASE_RECORDS, cook_id)
        .ok()??;
    serde_json::from_value(record.payload).ok()
}

/// The operator-facing stop reason, including the next action.
pub(crate) fn repro_passes_on_base_stop_reason(evidence: &CookReproBaseEvidence) -> String {
    format!(
        "repro gate passed on base `{}`, so it does not reproduce the issue: {}. Cook stopped and cancelled any in-flight agent attempt. Next action: change --repro/--repro-file to a command that fails on this base and passes once the issue is fixed, then start Cook again",
        evidence.base_sha,
        evidence
            .passing_on_base()
            .iter()
            .map(|command| format!("`{command}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Whether the candidate is repro-verified: every repro failed on base and
/// passed, as a visible candidate-bound gate, on the promoted candidate.
pub(crate) fn candidate_repro_verdict(
    repro: &[String],
    base: Option<&CookReproBaseEvidence>,
    promotion: &AgentTaskPromotionReport,
) -> AgentTaskReviewRepro {
    if repro.is_empty() {
        return AgentTaskReviewRepro::None;
    }
    let verified = base.is_some_and(|base| {
        base.reproduces()
            && repro.iter().all(|command| {
                // Base evidence keeps the declaration; candidate receipts keep the executed command.
                base.results
                    .iter()
                    .any(|result| &result.command == command && result.failed_on_base)
                    && promotion.has_visible_passed_gate_for_command(
                        &command.replace(COOK_BASE_SHA_PLACEHOLDER, &base.base_sha),
                    )
            })
    });
    if verified {
        AgentTaskReviewRepro::Verified
    } else {
        AgentTaskReviewRepro::FailedOnCandidate
    }
}

/// Hydrate the base copy of a gate workspace exactly as candidate gate setup
/// does: the checkout root plus every descendant root a gate names, such as
/// `cd php-transformer && composer test` (#16109), under the gates' own
/// environment. A failed install cannot establish a repro.
pub(super) fn hydrate_base_workspace(
    workspace: &std::path::Path,
    environment: &crate::agent_task_gate::AgentTaskGateEnvironmentPolicy,
    gate_commands: &[String],
    timeout: std::time::Duration,
) -> Result<()> {
    // Lab execution hydrates on the runner before running the command. Its
    // recorded extension/data input paths need not exist on this controller.
    if environment.lab_runner.is_some() {
        return Ok(());
    }
    let hydration = crate::agent_task_gate::GateHydrationEnvironment::prepare(environment)?;
    let policy = homeboy_core::deps::DependencyHydrationPolicy {
        timeout,
        environment: hydration.environment(),
        ..crate::agent_task_promotion::active_gate_supervision().map_or_else(
            homeboy_core::deps::DependencyHydrationPolicy::default,
            |supervision| homeboy_core::deps::DependencyHydrationPolicy {
                is_cancelled: supervision.is_cancelled.clone(),
                ..Default::default()
            },
        )
    };
    let setup = crate::agent_task_gate::hydrate_gate_dependencies(
        workspace,
        environment.hydrate_dependencies,
        "base_gate_workspace",
        &policy,
        environment,
        gate_commands,
    );
    let failed = setup.as_ref().ok().and_then(|(setup, _)| {
        setup
            .iter()
            .find(|outcome| outcome.status == homeboy_core::deps::DependencyHydrationStatus::Failed)
            .cloned()
    });
    hydration.finish(setup.is_ok() && failed.is_none());
    setup?;
    match failed {
        Some(failed) => Err(Error::internal_io(
            format!(
                "provider {} on package root {} ({}): {}",
                failed.provider_id,
                failed.package_root,
                failed.reason,
                failed.stderr.trim()
            ),
            Some("hydrate Cook base dependencies".to_string()),
        )),
        None => Ok(()),
    }
}

/// Materialize the immutable `base_sha` as a detached checkout next to the
/// repository and run `run` in the detached repository root. `run`
/// hydrates the dependencies its gates need ([`hydrate_base_workspace`]).
/// The checkout is removed before this returns.
pub(super) fn with_detached_base_checkout<T>(
    repository_root: &std::path::Path,
    base_sha: &str,
    run: impl FnOnce(&std::path::Path) -> Result<T>,
) -> Result<T> {
    let repository_root = repository_root.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("canonicalize Cook gate repository root".to_string()),
        )
    })?;
    // A repro base is a full checkout plus hydrated dependencies. It
    // belongs on the artifact volume beside the candidate baseline, not in the
    // process temp dir, which is often a small tmpfs (#11128, #17737).
    // Under test isolation the ambient artifact root is off limits; use the
    // isolation's runtime root, as engine temp does.
    let baseline_parent = match homeboy_core::paths::hermetic_runtime_root() {
        Some(root) => root,
        None => homeboy_core::artifacts::root()?,
    }
    .join("cook-baseline");
    std::fs::create_dir_all(&baseline_parent).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("create Cook repro base directory".to_string()),
        )
    })?;
    let baseline_root = tempfile::Builder::new()
        .prefix("gate-repro-")
        .tempdir_in(&baseline_parent)
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("create Cook repro base".to_string()),
            )
        })?;
    let baseline_path = baseline_root.path().join("base");
    homeboy_core::git::run_git(
        &repository_root,
        &[
            "worktree",
            "add",
            "--detach",
            &baseline_path.to_string_lossy(),
            base_sha,
        ],
        "materialize immutable Cook repro base",
    )
    .map_err(|error| {
        // Cook admission classifies checkout failures as infrastructure I/O.
        // Keep that classification (including storage exhaustion) and Git's evidence.
        let cause = error.details["io_error"]
            .as_str()
            .or_else(|| error.details["stderr"].as_str())
            .unwrap_or_default();
        let mut failure = Error::internal_io(cause, None);
        failure.message = if failure.is_storage_exhausted() {
            format!("{}: {}", failure.message, error.message)
        } else {
            error.message
        };
        failure.details = error.details;
        failure
    })?;
    let _lease = homeboy_core::worktree::cook_baselines::hold_cook_baseline(&baseline_path)?;
    let result = run(&baseline_path);
    homeboy_core::worktree::remove_linked_checkout(&repository_root, &baseline_path, true, None)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_repro_base_checkout_reports_its_exit() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let repo = tempfile::tempdir().expect("temporary repository");
            homeboy_core::test_support::run_git_fixture_command(repo.path(), &["init", "-q"]);
            let error = with_detached_base_checkout(
                repo.path(),
                "0000000000000000000000000000000000000000",
                |_| -> Result<()> { panic!("failed checkout must not run the gate") },
            )
            .expect_err("Git cannot check out a missing base commit");

            assert_eq!(error.code.as_str(), "internal.io_error");
            assert!(error
                .message
                .contains("materialize immutable Cook repro base"));
            let command = error.details["command"].as_str().expect("Git command");
            assert!(
                command.starts_with("git worktree add --detach "),
                "{command}"
            );
            assert_eq!(error.details["exit_code"], 128);
        });
    }

    #[test]
    fn repro_passing_on_base_names_no_dispatch_order() {
        let command = "exit 0";
        let gate = serde_json::from_value(serde_json::json!({
            "id": "gate-1",
            "status": "succeeded",
            "command": ["sh", "-c", command],
            "exit_code": 0,
        }))
        .expect("base gate report");
        let evidence = CookReproBaseEvidence {
            schema: COOK_REPRO_BASE_SCHEMA.to_owned(),
            base_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            results: vec![repro_base_result(command, gate).expect("passing base repro")],
        };

        let reason = repro_passes_on_base_stop_reason(&evidence);
        assert!(!reason.contains("dispatch"), "{reason}");
        assert!(
            reason.contains(&format!("passed on base `{}`", evidence.base_sha)),
            "{reason}"
        );
        assert!(
            reason.contains("does not reproduce the issue: `exit 0`"),
            "{reason}"
        );
        assert!(
            reason.contains("Cook stopped and cancelled any in-flight agent attempt."),
            "{reason}"
        );
        assert!(reason.ends_with("Next action: change --repro/--repro-file to a command that fails on this base and passes once the issue is fixed, then start Cook again"), "{reason}");
    }

    #[test]
    fn repro_verdict_matches_candidate_command_bound_to_cook_base() {
        let base_sha = "0123456789abcdef0123456789abcdef01234567";
        let checkout = serde_json::json!({
            "schema": "homeboy/agent-task-gate-candidate-checkout/v2",
            "commit": "candidate-commit",
            "tree": "candidate-tree",
        });
        for (declared, executed) in [
            (
                "check-fix __HOMEBOY_COOK_BASE_SHA__",
                "check-fix 0123456789abcdef0123456789abcdef01234567",
            ),
            ("test -f FIXED", "test -f FIXED"),
        ] {
            let base_gate = serde_json::from_value(serde_json::json!({
                "id": "gate-1",
                "status": "failed",
                "command": ["sh", "-c", executed],
                "exit_code": 1,
            }))
            .expect("base gate report");
            let base = CookReproBaseEvidence {
                schema: COOK_REPRO_BASE_SCHEMA.to_string(),
                base_sha: base_sha.to_string(),
                results: vec![repro_base_result(declared, base_gate).expect("failed base repro")],
            };
            let promotion = serde_json::from_value(serde_json::json!({
                "status": "applied",
                "source": {"kind": "fixture", "task_id": "task"},
                "to_worktree": "fixture",
                "target": {"worktree": "fixture"},
                "deterministic_gates": [{
                    "id": "gate-1",
                    "visibility": "visible",
                    "status": "succeeded",
                    "command": ["sh", "-c", executed],
                    "exit_code": 0,
                    "candidate_checkout": checkout,
                }],
                "provenance": {"candidate_checkout": checkout},
                "operator_notification": {"status": "completed", "message": "fixture"},
            }))
            .expect("promotion report");
            assert_eq!(
                candidate_repro_verdict(&[declared.to_string()], Some(&base), &promotion),
                AgentTaskReviewRepro::Verified,
                "{declared}",
            );
        }
    }

    #[test]
    fn only_a_repro_that_ran_decides_whether_base_reproduces() {
        for (status, termination, expected) in [
            ("failed", "completed", Some(true)),
            ("failed", "timed_out", None),
            ("succeeded", "completed", Some(false)),
            ("unavailable", "completed", None),
            ("deferred", "completed", None),
            ("skipped", "completed", None),
        ] {
            let gate: AgentTaskGateReport = serde_json::from_value(serde_json::json!({
                "id": "gate-1",
                "status": status,
                "termination": termination,
                "command": ["sh", "-c", "repro"],
                "exit_code": 0,
                "stdout": "",
                "stderr": "could not reach runner daemon",
            }))
            .expect("gate report");
            match (repro_base_result("repro", gate), expected) {
                (Ok(result), Some(failed)) => assert_eq!(result.failed_on_base, failed, "{status}"),
                (Err(error), None) => {
                    assert!(error.message.contains("did not run on base"), "{status}");
                    assert!(
                        error.message.contains("could not reach runner daemon"),
                        "{status}"
                    );
                }
                (other, _) => panic!("{status}: {other:?}"),
            }
        }
    }
}
