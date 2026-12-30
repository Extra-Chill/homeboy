//! Cook runtime driver and durable error reporting.

use super::cook::*;

/// Process-local dependencies for one Cook invocation. Production callers must
/// bind every dependency explicitly; there are no environment-derived stores or
/// optional side-effect/observer fallbacks in the execution API.
pub struct CookRuntime<'a> {
    executor: SharedAgentTaskExecutor,
    store: &'a CookRecipeStore,
    lifecycle_store: &'a AgentTaskLifecycleStore,
    side_effects: CookSideEffects<'a>,
    durable_observer: &'a CookProgressObserver<'a>,
    replay_keeps_recorded_transport: bool,
    workflow_instance: Option<String>,
    operator_continue_route: bool,
}

/// How often a workflow-step Cook re-drives a non-terminal Cook.
const WORKFLOW_STEP_COOK_POLL_INTERVAL: Duration = Duration::from_secs(15);

impl<'a> CookRuntime<'a> {
    fn new(
        executor: SharedAgentTaskExecutor,
        store: &'a CookRecipeStore,
        lifecycle_store: &'a AgentTaskLifecycleStore,
        side_effects: CookSideEffects<'a>,
        durable_observer: &'a CookProgressObserver<'a>,
    ) -> Self {
        Self {
            executor,
            store,
            lifecycle_store,
            side_effects,
            durable_observer,
            replay_keeps_recorded_transport: false,
            workflow_instance: None,
            operator_continue_route: false,
        }
    }

    /// Run as a step of workflow `instance`. The workflow owns this process,
    /// its cancellation and its deadline, so the Cook is re-driven until its
    /// disposition is terminal instead of returning an in-flight report.
    pub fn as_workflow_step(mut self, instance: Option<String>) -> Self {
        self.workflow_instance = instance;
        self
    }

    /// Replaying an existing attempt keeps the attempt transport recorded in
    /// its recipe instead of resetting to a local placement override. Adoption
    /// and terminal continuation drive a detached attempt and set this.
    pub fn replay_keeping_recorded_transport(mut self) -> Self {
        self.replay_keeps_recorded_transport = true;
        self
    }

    /// The operator continuation route (`agent-task recover`): an advanced
    /// attempt honors this process's explicit `--placement local` and records
    /// the continue-route authority on the selected attempt.
    pub fn operator_continue_route(mut self) -> Self {
        self.operator_continue_route = true;
        self
    }

    /// Bind a caller-owned finalizer while retaining native promotion, recovery,
    /// and durable operation-claim behavior.
    pub fn with_finalizer<F>(
        executor: SharedAgentTaskExecutor,
        store: &'a CookRecipeStore,
        lifecycle_store: &'a AgentTaskLifecycleStore,
        finalize: F,
        durable_observer: &'a CookProgressObserver<'a>,
    ) -> Self
    where
        F: FnMut(
                &AgentTaskLifecycleStore,
                &CookRequest,
                &str,
                &AgentTaskPromotionReport,
            ) -> Result<Value>
            + 'a,
    {
        Self::new(
            executor,
            store,
            lifecycle_store,
            CookSideEffects::new(finalize),
            durable_observer,
        )
    }

    /// Explicit production wiring with the standard side-effect boundary and a
    /// no-op foreground observer. Store selection remains the caller's job.
    pub fn production(
        executor: SharedAgentTaskExecutor,
        store: &'a CookRecipeStore,
        lifecycle_store: &'a AgentTaskLifecycleStore,
    ) -> Self {
        Self::production_with_observer(
            executor,
            store,
            lifecycle_store,
            &noop_cook_progress_observer,
        )
    }

    pub fn production_with_observer(
        executor: SharedAgentTaskExecutor,
        store: &'a CookRecipeStore,
        lifecycle_store: &'a AgentTaskLifecycleStore,
        durable_observer: &'a CookProgressObserver<'a>,
    ) -> Self {
        Self::new(
            executor,
            store,
            lifecycle_store,
            CookSideEffects::new(move |lifecycle_store, options, run_id, promotion| {
                publish_cook_candidate(
                    run_id,
                    CookPublication::Automatic(options, promotion),
                    &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                    CookStores {
                        recipe: store,
                        lifecycle: lifecycle_store,
                    },
                )
            }),
            durable_observer,
        )
    }
}

pub(super) fn noop_cook_progress_observer(_: &CookProgressEvent<'_>) -> Result<()> {
    Ok(())
}

// Tests may use a compact builder while asserting legacy durability cases. It
// is deliberately unavailable to production callers, which must supply a
// CookRuntime to CookService::run.
#[cfg(test)]
pub(crate) struct CookContext<'a> {
    pub options: CookRequest,
    pub executor: SharedAgentTaskExecutor,
    pub store: Option<&'a CookRecipeStore>,
    pub lifecycle_store: Option<&'a AgentTaskLifecycleStore>,
    pub side_effects: Option<CookSideEffects<'a>>,
    pub durable_observer: Option<&'a CookProgressObserver<'a>>,
    pub replay_keeps_recorded_transport: bool,
}

#[cfg(test)]
impl<'a> CookContext<'a> {
    pub(crate) fn new(options: CookRequest, executor: SharedAgentTaskExecutor) -> Self {
        Self {
            options,
            executor,
            store: None,
            lifecycle_store: None,
            side_effects: None,
            durable_observer: None,
            replay_keeps_recorded_transport: false,
        }
    }
}

#[cfg(test)]
pub(crate) fn run_cook(ctx: CookContext<'_>) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let store = match ctx.store {
        Some(store) => store.clone(),
        None => CookRecipeStore::from_current_data_root()?,
    };
    let lifecycle_store = match ctx.lifecycle_store {
        Some(store) => store.clone(),
        None => AgentTaskLifecycleStore::from_environment()?,
    };
    let mut side_effects = ctx.side_effects.unwrap_or_else(|| {
        CookSideEffects::new(|lifecycle_store, options, run_id, promotion| {
            publish_cook_candidate(
                run_id,
                CookPublication::Automatic(options, promotion),
                &mut crate::agent_task_finalization::RealAgentTaskPrFinalizationBackend,
                CookStores {
                    recipe: &store,
                    lifecycle: lifecycle_store,
                },
            )
        })
    });
    let observer = ctx.durable_observer.unwrap_or(&noop_cook_progress_observer);
    run_cook_with_runtime(
        ctx.options,
        ctx.executor,
        CookStores {
            recipe: &store,
            lifecycle: &lifecycle_store,
        },
        &mut side_effects,
        observer,
        ctx.replay_keeps_recorded_transport,
        false,
    )
}

/// Sole public Cook execution entrypoint.
pub struct CookService;

impl CookService {
    /// Start a fresh Cook from a caller-built request.
    pub fn run(
        request: CookRequest,
        runtime: CookRuntime<'_>,
    ) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
        Self::run_with_wait(request, runtime, || {
            std::thread::sleep(WORKFLOW_STEP_COOK_POLL_INTERVAL)
        })
    }

    pub(super) fn run_with_wait(
        request: CookRequest,
        runtime: CookRuntime<'_>,
        wait: impl FnMut(),
    ) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
        let CookRuntime {
            executor,
            store,
            lifecycle_store,
            mut side_effects,
            durable_observer,
            replay_keeps_recorded_transport,
            workflow_instance,
            operator_continue_route: _,
        } = runtime;
        drive_until_terminal(
            workflow_instance.is_some(),
            || {
                run_cook_with_runtime(
                    request.clone(),
                    executor.clone(),
                    CookStores {
                        recipe: store,
                        lifecycle: lifecycle_store,
                    },
                    &mut side_effects,
                    durable_observer,
                    replay_keeps_recorded_transport,
                    workflow_instance.is_some(),
                )
                .map(|result| {
                    let disposition = result.value.disposition;
                    (result, disposition)
                })
            },
            wait,
        )
    }

    /// Advance an existing Cook attempt by identity. The request is rebuilt
    /// from the durable recipe here, once, with the dispatcher/local-placement
    /// rule applied by [`cook_attempt_transport`]; callers never rebuild it.
    pub fn advance(
        cook_id: &str,
        run_id: &str,
        resolve_dispatcher: &CookDispatcherResolver<'_>,
        runtime: CookRuntime<'_>,
    ) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
        let recipe = runtime.store.load_recipe(cook_id)?;
        let continued = runtime
            .operator_continue_route
            .then(|| runtime.lifecycle_store.read_record(run_id))
            .transpose()?;
        let transport =
            cook_attempt_transport(&recipe, run_id, continued.as_ref(), resolve_dispatcher)?;
        let request = cook_attempt_request(&recipe, run_id, &transport)?;
        if let CookAttemptTransport::OperatorLocal(decision) = transport {
            agent_task_lifecycle::transition_execution_placement_for_continuation_in_store(
                runtime.lifecycle_store,
                run_id,
                decision,
            )?;
        }
        if runtime.operator_continue_route {
            agent_task_lifecycle::exact_record_in_store(runtime.lifecycle_store, run_id)?;
        }
        Self::run(request, runtime)
    }
}

/// Rebuilds the attempt dispatcher recorded in a recipe's `attempt_dispatch`.
pub type CookDispatcherResolver<'a> =
    dyn Fn(&Value) -> Result<Option<Arc<dyn AgentTaskCookAttemptDispatcher>>> + 'a;

/// Where an advanced attempt runs.
pub enum CookAttemptTransport {
    /// The recipe's recorded attempt dispatcher.
    Recorded(Option<Arc<dyn AgentTaskCookAttemptDispatcher>>),
    /// The operator's explicit `--placement local` replacing a recorded
    /// placement after a pre-provider failure.
    OperatorLocal(homeboy_lab_contract::ExecutionPlacementDecision),
}

/// The dispatcher/local-placement rule for advancing one recorded attempt.
/// Only the operator continuation route, which names the attempt record it
/// continues, honors `--placement local`; every other path binds the recipe's
/// recorded dispatcher.
pub fn cook_attempt_transport(
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    operator_continue: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    resolve_dispatcher: &CookDispatcherResolver<'_>,
) -> Result<CookAttemptTransport> {
    if let Some(record) = operator_continue {
        recipe_attempt(recipe, run_id)?;
        if let Some(decision) = explicit_local_continuation_decision(record)? {
            return Ok(CookAttemptTransport::OperatorLocal(decision));
        }
    }
    resolve_dispatcher(&recipe.promotion_transport["attempt_dispatch"])
        .map(CookAttemptTransport::Recorded)
}

/// The one loader of an existing attempt's request: the durable recipe bound
/// to `transport`, with the exact recorded attempt as its identity.
pub fn cook_attempt_request(
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    transport: &CookAttemptTransport,
) -> Result<CookRequest> {
    let attempt = recipe_attempt(recipe, run_id)?;
    let mut request = match transport {
        CookAttemptTransport::Recorded(dispatcher) => {
            super::reconstruct_options_with_dispatcher(recipe, dispatcher.clone())?
        }
        CookAttemptTransport::OperatorLocal(_) => {
            super::reconstruct_options_without_dispatcher(recipe)?
        }
    };
    request.identity.initial_run_id = attempt.run_id.clone();
    request.identity.initial_plan = attempt.plan.clone();
    Ok(request)
}

fn recipe_attempt<'a>(
    recipe: &'a super::AgentTaskCookRecipe,
    run_id: &str,
) -> Result<&'a super::AgentTaskCookRecipeAttempt> {
    recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "selected attempt is absent from its durable Cook recipe",
                Some(run_id.to_string()),
                None,
            )
        })
}

/// The replacement placement an operator's explicit `--placement local`
/// requests for a recorded attempt, if this process carries one.
fn explicit_local_continuation_decision(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<Option<homeboy_lab_contract::ExecutionPlacementDecision>> {
    if !homeboy_core::resource_policy_context::captured_context()
        .is_some_and(|context| context.local_override)
    {
        return Ok(None);
    }
    let prior = record
        .execution_placement_decision()
        .cloned()
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "execution_placement_decision",
                "durable Cook attempt has no placement decision",
                Some(record.run_id.clone()),
                None,
            )
        })?;
    Ok(Some(homeboy_lab_contract::ExecutionPlacementDecision::new(
        prior.policy_id,
        prior.policy_revision,
        prior.identity,
        homeboy_lab_contract::Placement::Local,
        homeboy_lab_contract::ExecutionPlacementRequirement::Either,
        homeboy_lab_contract::EffectiveExecutionPlacement::Local,
        None,
        homeboy_lab_contract::ExecutionPlacementFallback {
            local_allowed: false,
            reason: None,
        },
        homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
            authorized: true,
            authority: Some("operator --placement local".to_string()),
        },
    )))
}

/// Re-drive only the already-admitted Cook. Non-workflow callers keep their
/// one-report contract; workflow steps wait for a terminal disposition. A
/// workflow step that finds another live controller driving the Cook observes
/// it until it can drive again, instead of failing the Cook (#19709).
fn drive_until_terminal<T>(
    workflow_step: bool,
    mut drive: impl FnMut() -> Result<(T, CookDisposition)>,
    mut wait: impl FnMut(),
) -> Result<T> {
    loop {
        match drive() {
            Ok((report, disposition)) if !workflow_step || disposition.is_terminal() => {
                return Ok(report)
            }
            Ok(_) => {}
            Err(error) if workflow_step && super::is_cook_driver_contention(&error.details) => {}
            Err(error) => return Err(error),
        }
        wait();
    }
}

#[cfg(test)]
mod workflow_step_tests {
    use super::*;

    #[test]
    fn workflow_step_cook_waits_until_terminal() {
        let mut calls = 0;
        let mut waits = 0;
        let outcome = drive_until_terminal(
            true,
            || {
                calls += 1;
                Ok(if calls == 1 {
                    (("queued", 75), CookDisposition::InFlight)
                } else {
                    (("succeeded", 0), CookDisposition::Terminal)
                })
            },
            || waits += 1,
        )
        .unwrap();
        assert_eq!(outcome, ("succeeded", 0));
        assert_eq!((calls, waits), (2, 1));
    }

    #[test]
    fn workflow_step_observes_a_live_controller_instead_of_failing() {
        let root = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(root.path().to_path_buf());
        // Another live controller (a daemon job thread here) drives the Cook.
        let live = store.try_acquire_cook_driver("cook").unwrap().unwrap();
        let drive = || match store.try_acquire_cook_driver("cook")? {
            Some(_driver) => Ok(("succeeded", CookDisposition::Terminal)),
            None => Err(store.cook_driver_contention("cook")?),
        };

        let foreground = std::thread::scope(|scope| {
            scope
                .spawn(|| drive_until_terminal(false, drive, || panic!("no wait")))
                .join()
                .unwrap()
        });
        let contention = foreground.expect_err("a foreground loser reports the contention");
        assert!(super::super::is_cook_driver_contention(&contention.details));
        assert!(contention.message.contains("already being driven"));

        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let outcome = std::thread::scope(|scope| {
            let step = scope.spawn(move || {
                drive_until_terminal(true, drive, || {
                    let _ = observed_tx.send(());
                    std::thread::sleep(std::time::Duration::from_millis(10));
                })
            });
            observed_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the workflow step observes the live controller");
            drop(live);
            step.join().unwrap()
        });
        assert_eq!(outcome.unwrap(), "succeeded");
    }

    #[test]
    fn foreground_cook_keeps_its_in_flight_report() {
        let report = drive_until_terminal(
            false,
            || Ok((("queued", 75), CookDisposition::InFlight)),
            || panic!("a foreground caller must not wait"),
        )
        .unwrap();
        assert_eq!(report, ("queued", 75));
    }
}

fn run_cook_with_runtime(
    mut options: CookRequest,
    executor: SharedAgentTaskExecutor,
    stores: CookStores<'_>,
    side_effects: &mut CookSideEffects<'_>,
    durable_observer: &CookProgressObserver<'_>,
    replay_keeps_recorded_transport: bool,
    workflow_step: bool,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let CookStores {
        recipe: store,
        lifecycle: lifecycle_store,
    } = stores;
    // A repro also gates the candidate (#17653).
    options.gates.include_repro_in_candidate_gates();
    // One controller drives a Cook at a time (#15566). Held for the whole
    // run, released when this returns or the process dies.
    // Losing that race writes nothing: the live controller owns the Cook.
    let mut startup = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
    let Some(driver) = startup.time("cook.startup.driver_lock", || {
        store.try_acquire_cook_driver(&options.identity.cook_id)
    })?
    else {
        return Err(store.cook_driver_contention(&options.identity.cook_id)?);
    };
    if workflow_step {
        bind_current_workflow_attempt(stores, &mut options)?;
    }
    let existing = startup.time("cook.startup.attempt_lookup", || -> Result<_> {
        if !lifecycle_store.record_exists(&options.identity.initial_run_id)? {
            return Ok(None);
        }
        let record = lifecycle_store.read_record_bounded(&options.identity.initial_run_id)?;
        let repair_queued =
            super::cook_feedback_work::target_repair_queued(lifecycle_store, &record)?;
        Ok(Some((record, repair_queued)))
    })?;
    if let Some((record, repair_queued)) = existing {
        if repair_queued {
            return Ok(super::cook_delivery::target_repair_pending(
                stores,
                &options.identity.cook_id,
                &record.run_id,
                Vec::new(),
            ));
        }
        // A workflow observes an outbox-owned attempt without claiming it or
        // bypassing its scheduling deadline. The exact child holds the driver
        // lock from before its claim through execution.
        if record.state() == homeboy_lifecycle_contract::RunExecutionState::Queued {
            if record.execution_scheduling().is_some_and(|scheduling| {
                scheduling.runtime_deferred
                    && scheduling.transport_attempts.is_some()
                    && scheduling.current_intent_id.is_some()
            }) {
                return Ok(super::cook_pre_execution::queued_for_transport_retry(
                    stores,
                    &options.identity.cook_id,
                    &record.run_id,
                ));
            }
            if workflow_step && record.current_execution_intent_id().is_some() {
                return Ok(stores.report(CookReportInput {
                    cook_id: options.identity.cook_id.clone(),
                    status: homeboy_core::cook_status::CookStatus::Queued,
                    disposition: CookDisposition::InFlight,
                    attempts: Vec::new(),
                    finalization: None,
                    stop_reason: None,
                    exit_code: 0,
                    invocation_latest_run_id: Some(&record.run_id),
                }));
            }
        }
    }
    if options
        .gates
        .gate_environment
        .admitted_component_id
        .is_none()
    {
        options.gates.gate_environment.admitted_component_id =
            cook_repository_identity_component_id(&options.identity.initial_plan);
    }
    let notification_options = options.clone();
    let timing_store = lifecycle_store
        .open_observation_initialized()
        .map_err(|error| {
            homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
        })
        .ok();
    let _execution = timing_store.as_ref().map(|store| {
        store
            .phase_timer(&options.identity.initial_run_id)
            .into_guard("cook.execution")
    });
    let mut result = run_cook_reported(
        stores,
        options,
        executor,
        side_effects,
        Some(durable_observer),
        replay_keeps_recorded_transport,
        workflow_step,
    );
    if let Ok(result) = &mut result {
        // A CI-deferred Cook resolves here, without an operator `recover`:
        // a settled receipt makes the report terminal and announced below.
        // Announce the CI wait before polling, so the submitting client can
        // release resources held only for provider work (the local dispatch
        // slot) while required checks run remotely.
        if result.value.status == homeboy_core::cook_status::CookStatus::AwaitingCi {
            if let Some(run_id) = result.value.latest_run_id.clone() {
                let attempt = result.value.attempts.len() as u32;
                if let Err(error) = super::cook::report_cook_progress(
                    lifecycle_store,
                    Some(durable_observer),
                    &result.value.cook_id,
                    &run_id,
                    super::cook_ci::AWAITING_CI_PHASE,
                    attempt,
                    Some("waiting for required PR checks"),
                ) {
                    homeboy_core::log_status!(
                        "agent-task",
                        "Cook CI wait progress failed: {}",
                        error
                    );
                }
            }
        }
        // Red required CI goes back to the agent: the next attempt is
        // dispatched on the same PR branch, and the attempt boundary
        // announces it as the normal Cook retry notification.
        match super::cook_ci::settle_awaiting_ci(
            store,
            &mut result.value,
            &mut result.exit_code,
            super::cook_ci::CookCiWait {
                source: &homeboy_core::git::cook_ci::GithubCookCi,
                cadence: super::cook_ci::CookCiPollCadence::DEFAULT,
                sleep: &mut std::thread::sleep,
                dispatch_retry: &super::cook_ci::dispatch_ci_retry_through_recovery,
            },
        ) {
            Ok(Some(successor)) => {
                homeboy_core::log_status!(
                    "agent-task",
                    "Required CI failed; dispatched attempt {} with the failing checks as feedback",
                    successor
                );
            }
            Ok(None) => {}
            Err(error) => {
                homeboy_core::log_status!("agent-task", "Cook CI polling failed: {}", error);
            }
        }
        super::cook_promotion::bind_report_to_stores(
            &mut result.value,
            store,
            lifecycle_store,
            result.exit_code != 0,
        );
        if result.value.disposition.is_terminal() {
            if let Err(error) = super::cook::finalize_cook_destination_worktree(
                lifecycle_store,
                &notification_options,
                result.value.status,
            ) {
                homeboy_core::log_status!(
                    "agent-task",
                    "Cook destination worktree finalization failed: {}",
                    error
                );
            }
            if let Err(error) = finish_cook_terminal_with_report(
                lifecycle_store,
                &result.value.cook_id,
                (
                    &result.value,
                    cook_component(&notification_options).as_deref(),
                    result.exit_code,
                ),
            ) {
                homeboy_core::log_status!(
                    "agent-task",
                    "Cook terminal persistence failed: {}",
                    error
                );
            }
        }
    }
    if result.is_err() {
        // This driver is leaving on an admission or execution error without a
        // terminal report. Release ownership first so settlement can observe
        // that no controller drives the Cook any more, then record whatever
        // already ended; its rows follow the recorded outcome.
        let cook_id = notification_options.identity.cook_id.clone();
        drop(driver);
        if let Err(error) = finish_cook_terminal(lifecycle_store, &cook_id) {
            homeboy_core::log_status!(
                "agent-task",
                "Cook {} settlement after driver error failed: {}",
                cook_id,
                error
            );
        }
    } else {
        drop(driver);
    }
    result
}

/// Select the current attempt before the spine can validate or judge the
/// original attempt. The caller holds the Cook driver lock across selection
/// and execution, and still owns the request's transport adapter.
fn bind_current_workflow_attempt(stores: CookStores<'_>, options: &mut CookRequest) -> Result<()> {
    if !stores.recipe.recipe_exists(&options.identity.cook_id) {
        return Ok(());
    }
    let recipe = stores.recipe.load_recipe(&options.identity.cook_id)?;
    if recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == options.identity.initial_run_id)
    {
        // Admission can be interrupted before the first index entry exists.
        // Match the original request until there is an indexed successor.
        let latest =
            agent_task_lifecycle::resolve_run_id_in_store(stores.lifecycle, &recipe.cook_id)?;
        if latest != recipe.cook_id && latest != options.identity.initial_run_id {
            let attempt = recipe_attempt(&recipe, &latest)?;
            options.identity.initial_run_id = attempt.run_id.clone();
            options.identity.initial_plan = attempt.plan.clone();
        }
    }
    Ok(())
}

/// Settle and announce a Cook only once its end-to-end outcome is terminal.
/// Safe for repeated delivery, including attempts that outlive their driver.
pub fn finish_cook_terminal(lifecycle: &AgentTaskLifecycleStore, cook_id: &str) -> Result<()> {
    if let Some((report, exit_code)) = settle_undriven_cook(lifecycle, cook_id)? {
        crate::agent_task_notify::cook_terminal_in_store(lifecycle, &report, None, exit_code);
    }
    Ok(())
}

/// Record the outcome of a Cook that ended without a live driver's terminal
/// report, once its settled observation says it has ended, and re-project its
/// rows from that outcome. Returns the fallback report to announce.
pub(crate) fn settle_undriven_cook(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<Option<(AgentTaskCookReport, i32)>> {
    // Settlement is about the latest attempt, not the attempt a reader
    // selects for candidate recovery. An older candidate can otherwise hide
    // a newer admission or pre-execution failure.
    let run_id = agent_task_lifecycle::resolve_run_id_in_store(lifecycle, cook_id)?;
    let mut record = lifecycle.read_record_bounded(&run_id)?;
    if run_id == cook_id && !record.state().is_terminal() {
        // Before the index is published, the handoff can already name its
        // exact materializing attempt. Do not overlook that child's verdict.
        record = cook_observation_in_store(lifecycle, cook_id)?;
    }
    use agent_task_lifecycle::cook_run_state::cook_settlement;
    let recipes = CookRecipeStore::new(lifecycle.roots().clone());
    let state = agent_task_lifecycle::CookRunState::of(&record);
    if !state.terminal || state.live_gate.is_some() || recipes.cook_driver_held(cook_id)? {
        return Ok(None);
    }
    if !cook_settlement(&record, cook_id)?.is_settled(&record, false)
        || super::cook_feedback_work::target_repair_queued(lifecycle, &record)?
    {
        return Ok(None);
    }
    let status = state
        .status
        .cook_status()
        .unwrap_or_else(|| super::cook_projections::terminal_fallback_status(record.state()));
    let failed = record.state() != homeboy_lifecycle_contract::RunExecutionState::Succeeded;
    let mut report =
        crate::agent_task_notify::terminal_attempt_report(cook_id, &record.run_id, status);
    report.stop_reason = record.runner_phase().failure()["message"]
        .as_str()
        .or_else(|| {
            record
                .execution_step_failure()
                .and_then(|failure| failure["message"].as_str())
        })
        .or_else(|| Some(record.controller_failure()?.message.as_str()))
        .or_else(|| {
            record
                .detached_handoff()
                .and_then(crate::agent_task_lifecycle::DetachedHandoff::reason)
        })
        .map(str::to_string);
    report.report_stores = Some((recipes, lifecycle.clone()));
    agent_task_lifecycle::settle_cook_root_in_store(lifecycle, cook_id, &record.run_id)?;
    Ok(Some((report, i32::from(failed))))
}

pub(super) fn finish_cook_terminal_with_report(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
    (report, component, exit_code): (&AgentTaskCookReport, Option<&str>, i32),
) -> Result<()> {
    // A continuation pass driving this Cook is done with it once the outcome
    // is terminal; settle its claim before the announcement reads the run, so
    // a published delivery announces Completed rather than a live owner
    // (#19370).
    let handed_over = super::cook_recipe::complete_lent_continuation_at_terminal(
        cook_id,
        exit_code,
        report.disposition,
    );
    let persistence = agent_task_lifecycle::record_cook_terminal_with_declaration_in_store(
        lifecycle,
        report.latest_run_id.as_deref().unwrap_or(cook_id),
        report.status,
        exit_code,
        report.stop_reason.as_deref(),
        report
            .intentional_no_change
            .as_ref()
            .map(|report| &report.declaration),
    );
    // A terminal report is already available; a failed observation write
    // must not discard the only notification of that outcome.
    crate::agent_task_notify::cook_terminal_in_store(lifecycle, report, component, exit_code);
    handed_over.and(persistence.map(|_| ()))
}

/// The component a cook is working on, for notification attribution.
///
/// Read from the plan's own component contract rather than parsed out of the
/// worktree handle, so a renamed or detached worktree cannot mislabel it.
pub(super) fn cook_component(options: &CookRequest) -> Option<String> {
    options
        .identity
        .initial_plan
        .component_contracts
        .iter()
        .chain(
            options
                .identity
                .initial_plan
                .tasks
                .iter()
                .flat_map(|task| task.component_contracts.iter()),
        )
        .find_map(|contract| contract.slug.clone())
}

pub(crate) fn exhausted_budget_guidance(
    max_attempts: u32,
    budget: &AgentTaskExecutionBudget,
    reason: &str,
) -> String {
    format!(
        "Cook stopped during gate or provider remediation because {reason} was exhausted. Configured budget: --max-attempts {}, --max-provider-executions {}, --max-same-provider-retries {}, provider rotations {}. Start a new Cook with `--max-attempts {} --max-provider-executions {} --max-same-provider-retries {}`; rotations cannot fund same-provider gate retries.",
        max_attempts,
        budget.max_provider_executions,
        budget.max_same_provider_retries,
        budget.max_provider_rotations,
        max_attempts,
        max_attempts,
        max_attempts.saturating_sub(1),
    )
}

/// Report the spine's outcome against explicit roots: convert a post-
/// materialization controller error into the durable Cook result contract, then
/// publish terminal progress for the attempt that produced it.
fn run_cook_reported(
    stores: CookStores<'_>,
    options: CookRequest,
    executor: SharedAgentTaskExecutor,
    side_effects: &mut CookSideEffects<'_>,
    durable_observer: Option<&CookProgressObserver<'_>>,
    replay_keeps_recorded_transport: bool,
    workflow_step: bool,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let CookStores {
        recipe: store,
        lifecycle: lifecycle_store,
    } = stores;
    let mut failure_options = options.clone();
    let mut result = match run_cook_spine(
        stores,
        options,
        executor,
        side_effects,
        durable_observer,
        replay_keeps_recorded_transport,
        workflow_step,
    ) {
        Ok(result) => result,
        Err(mut error) => {
            if let Some(report) =
                super::cook_admission_key::admitted_cook_report(store, lifecycle_store, &error)
            {
                return Ok(report);
            }
            if error.details["concurrent_cook_creation_loser"] == Value::Bool(true) {
                let mut report = stores.report(CookReportInput {
                        cook_id: failure_options.identity.cook_id.clone(),
                        status: homeboy_core::cook_status::CookStatus::DurableFailure,
                        disposition: CookDisposition::Terminal,
                        attempts: Vec::new(),
                        finalization: None,
                        stop_reason: Some(format!(
                            "another request already owns this Cook id; this request did not modify its durable plan: {}",
                            error.message
                        )),
                        exit_code: 1,
                        invocation_latest_run_id: None,
                    },
                );
                // The collided identifier belongs to the elected creator. A
                // loser may report the collision, but must not attach a
                // controller failure to, reconcile, or otherwise terminalize
                // the creator's lifecycle attempt.
                report.value.failure_context = None;
                return Ok(report);
            }
            let admission_run_id = error
                .details
                .as_object_mut()
                .and_then(|details| details.remove("cook_admission_run_id"))
                .and_then(|run_id| run_id.as_str().map(str::to_string));
            if let Some(run_id) = admission_run_id.as_deref() {
                if let Ok(recipe) = store.load_recipe(&failure_options.identity.cook_id) {
                    if let Some(attempt) = recipe
                        .attempts
                        .iter()
                        .find(|attempt| attempt.run_id == run_id)
                    {
                        failure_options.identity.initial_run_id = attempt.run_id.clone();
                        failure_options.identity.initial_plan = attempt.plan.clone();
                    }
                }
            }
            // Recipe persistence is the first half of Cook admission. If the
            // lifecycle row or index write failed transiently, complete the
            // same immutable attempt now rather than returning a partial Cook
            // whose advertised continuation has no record to address (#10849).
            //
            // Admission is incomplete only when the lifecycle row or the Cook
            // index is missing. Recovering unconditionally would also rewrite a
            // later controller-side rejection — a managed workspace that is no
            // longer active, say — whose durable failure is the correct answer.
            let admission_incomplete = !lifecycle_store
                .record_exists(&failure_options.identity.initial_run_id)
                .unwrap_or(false)
                || lifecycle_store
                    .read_cook_index(&failure_options.identity.cook_id)
                    .is_err();
            if admission_incomplete && store.recipe_exists(&failure_options.identity.cook_id) {
                match super::cook_pre_execution::recover_recipe_attempt_with_stores(
                    store,
                    lifecycle_store,
                    &failure_options.identity.initial_run_id,
                ) {
                    Ok(Some(_)) => {
                        attach_error_detail(
                            &mut error,
                            "cook_materialized_by_invocation",
                            Value::Bool(true),
                        );
                    }
                    Ok(None) => {}
                    // Materialization itself failed: keep its cause beside
                    // the original error so the report names why the attempt
                    // has no lifecycle record (#19411).
                    Err(materialization_error) => attach_error_detail(
                        &mut error,
                        "cook_materialization_failure",
                        bounded_error_diagnostic(&materialization_error),
                    ),
                }
            }
            if let Some(report) = super::cook_pre_execution::defer_transient_transport_failure(
                stores,
                &failure_options.identity.cook_id,
                &failure_options.identity.initial_run_id,
                &mut error,
            )? {
                return Ok(report);
            }
            // Once the attempt exists, a controller-side validation failure has
            // not reached a provider and must retain the pre-execution contract.
            if let Ok(mut record) =
                lifecycle_store.read_record(&failure_options.identity.initial_run_id)
            {
                if store.data_root() == lifecycle_store.data_root()
                    && (record.state() == homeboy_lifecycle_contract::RunExecutionState::Queued
                        || (error.details["attempts"].is_u64()
                            && error.code == homeboy_core::ErrorCode::GitTransientTransport
                            && record.state()
                                == homeboy_lifecycle_contract::RunExecutionState::Running))
                    && record.plan_id == failure_options.identity.initial_plan.plan_id
                {
                    let phase = pre_execution_failure_phase(&error, None);
                    record_pre_execution_failure(
                        lifecycle_store,
                        &failure_options.identity.initial_plan,
                        &failure_options.identity.initial_run_id,
                        &error,
                        phase,
                    )?;
                    record =
                        lifecycle_store.read_record(&failure_options.identity.initial_run_id)?;
                }
                if record.runner_phase().pre_execution_failure.is_some() {
                    return Ok(pre_execution_failure_report(
                        stores,
                        failure_options.identity.cook_id.clone(),
                        vec![AgentTaskCookAttemptReport {
                            attempt: 1,
                            run_id: failure_options.identity.initial_run_id.clone(),
                            run_state: format!("{:?}", record.state()),
                            promotion: None,
                            feedback: None,
                        }],
                        pre_execution_failure_details(Some(&record), &error),
                        error,
                        Some(&failure_options.identity.initial_run_id),
                    ));
                }
            }
            return durable_cook_error_report_with_store(
                store,
                lifecycle_store,
                &failure_options,
                error,
            );
        }
    };
    // Recompute every durable projection before terminal progress is observed.
    // The spine can construct reports in legacy helpers, but its caller owns
    // these roots and terminal observers must never receive ambient evidence.
    super::cook_promotion::bind_report_to_stores(
        &mut result.value,
        store,
        lifecycle_store,
        result.exit_code != 0,
    );
    if let Some(run_id) = result.value.latest_run_id.as_deref() {
        let attempt = result
            .value
            .attempts
            .last()
            .map(|attempt| attempt.attempt)
            .unwrap_or(1);
        let phase = result.value.disposition.phase();
        if let Err(error) = report_cook_progress_with_activity(
            lifecycle_store,
            durable_observer,
            &result.value.cook_id,
            run_id,
            phase,
            attempt,
            Some(result.value.status.as_str()),
            None,
            (phase == "terminal").then_some(result.exit_code == 0),
            (phase == "terminal")
                .then(|| {
                    result.value.failure_context.as_ref().and_then(|context| {
                        context
                            .legal_actions
                            .iter()
                            .find(|action| action.action == "retry")
                            .map(|action| action.command.as_str())
                    })
                })
                .flatten(),
        ) {
            return durable_cook_error_report_with_store(
                store,
                lifecycle_store,
                &failure_options,
                error,
            );
        }
        if phase == "terminal" {
            if let Err(error) =
                agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
                    lifecycle_store,
                    run_id,
                    result.value.status,
                    result.exit_code,
                    result.value.stop_reason.as_deref(),
                )
                .and_then(|_| store.settle_continuations_driven_inline(&result.value.cook_id))
            {
                return durable_cook_error_report_with_store(
                    store,
                    lifecycle_store,
                    &failure_options,
                    error,
                );
            }
        }
    }
    Ok(result)
}

/// Convert an error that occurs after recipe materialization into the normal
/// Cook result contract. Errors before materialization still return unchanged:
/// they have no durable identity and therefore no legal recovery command.
#[cfg(test)]
pub(super) fn durable_cook_error_report(
    options: &CookRequest,
    error: Error,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let store = CookRecipeStore::from_current_data_root()?;
    durable_cook_error_report_with_store(&store, &store.lifecycle_store(), options, error)
}

/// The durable failure report, bound to the roots its caller owns.
///
/// This function reads the recipe from an
/// injected `CookRecipeStore` and used to write the controller failure through
/// ambient `agent_task_lifecycle` shims, so a Cook whose recipe lives in an
/// injected home had its failure diagnostic recorded in whatever home the
/// environment pointed at — and nothing failed while doing it: the report still
/// returned, the recipe still read back correct, and only the cause went
/// missing. That is the split `KNOWN_MIXED_STORE_FUNCTIONS` was written for; it
/// stayed invisible to the scanner because it reached through wrappers instead
/// of naming a store constructor (#7505).
pub(super) fn durable_cook_error_report_with_store(
    store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    error: Error,
) -> Result<AgentTaskRunResult<AgentTaskCookReport>> {
    let stores = CookStores {
        recipe: store,
        lifecycle: lifecycle_store,
    };
    // The attempt record is presentation only — a missing one degrades to an
    // empty attempts list, exactly as the ambient read's `.ok()` already did.
    let attempt_record = |run_id: &str| {
        agent_task_lifecycle::reconcile_status_in_store(
            lifecycle_store,
            run_id,
            agent_task_lifecycle::AgentTaskStatusOptions::default(),
            false,
        )
        .ok()
        .map(|outcome| outcome.record)
    };
    if store.recipe_exists(&options.identity.cook_id) {
        let attempts = store
            .load_recipe(&options.identity.cook_id)
            .ok()
            .and_then(|recipe| recipe.attempts.last().cloned())
            .and_then(|attempt| {
                attempt_record(&attempt.run_id).map(|record| AgentTaskCookAttemptReport {
                    attempt: attempt.attempt,
                    run_id: attempt.run_id,
                    run_state: format!("{:?}", record.state()),
                    promotion: None,
                    feedback: None,
                })
            })
            .into_iter()
            .collect::<Vec<_>>();
        // This controller failed, but another live process still carries the
        // run (a continuation worker running its gates, say). The Cook has not
        // stopped: report it in flight under that owner, with no terminal
        // verdict, controller failure or announcement, so a waiting workflow
        // step keeps waiting for the real outcome (#20241).
        let carried_run = attempts
            .last()
            .map(|attempt| attempt.run_id.as_str())
            .into_iter()
            .chain([options.identity.initial_run_id.as_str()])
            .find_map(|run_id| {
                let record = lifecycle_store.read_record(run_id).ok()?;
                agent_task_lifecycle::CookRunState::carried_by_another_process(&record)
                    .map(|pid| (record.run_id, pid))
            });
        if let Some((run_id, owner_pid)) = carried_run {
            return Ok(stores.report(CookReportInput {
                cook_id: options.identity.cook_id.clone(),
                status: homeboy_core::cook_status::CookStatus::InFlight,
                disposition: CookDisposition::InFlight,
                attempts,
                finalization: None,
                stop_reason: Some(format!(
                    "this controller stopped ({}), but owner pid {owner_pid} still carries the run; watch with `homeboy agent-task status {run_id}`",
                    error.message
                )),
                exit_code: 0,
                invocation_latest_run_id: Some(&run_id),
            }));
        }
        let mut report = stores.report(CookReportInput {
            cook_id: options.identity.cook_id.clone(),
            status: homeboy_core::cook_status::CookStatus::DurableFailure,
            disposition: CookDisposition::Terminal,
            attempts,
            finalization: None,
            stop_reason: Some(
                "Cook stopped after durable creation; use the recovery actions in \
                 failure_context to inspect or continue it."
                    .to_string(),
            ),
            exit_code: 1,
            // A controller failure still belongs to THIS invocation. Without
            // this, the report — and every recovery command
            // `cook_failure_context` stamps with it — falls back to the
            // cross-invocation Cook index and can name a prior session's run.
            invocation_latest_run_id: Some(&options.identity.initial_run_id),
        });
        // Failure-context projection can fail (for example while reading runner-only
        // evidence). Recording the cause must not depend on that projection.
        let diagnostic = bounded_error_diagnostic(&error);
        if agent_task_lifecycle::run_record_exists_in_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )? {
            agent_task_lifecycle::record_cook_controller_failure_in_store(
                lifecycle_store,
                &options.identity.initial_run_id,
                &diagnostic,
            )?;
        }
        let attempt_materialized = agent_task_lifecycle::run_record_exists_in_store(
            lifecycle_store,
            &options.identity.initial_run_id,
        )?;
        if !attempt_materialized {
            // No lifecycle record holds the controller failure, so the report
            // is the only carrier of the cause. `primary_failure` survives
            // failure-context re-projection, which rebuilds from durable
            // records only (#19411).
            report.value.primary_failure = Some(materialization_primary_failure(
                &options.identity.cook_id,
                &options.identity.initial_run_id,
                &error,
                diagnostic.clone(),
            ));
        }
        if let Some(context) = &mut report.value.failure_context {
            // This is a controller failure, not a provider attempt. Keep a
            // bounded, redacted cause so continuation never needs redispatch.
            context.phase = "controller".to_string();
            context.reason_code = error.code.as_str().to_string();
            context.diagnostic = Some(diagnostic);
        }
        return Ok(report);
    }
    Err(error)
}

/// Insert one detail into an error, promoting non-object details to an object
/// that keeps the original value under `original_details`.
fn attach_error_detail(error: &mut Error, key: &str, value: Value) {
    if !error.details.is_object() {
        let original = std::mem::take(&mut error.details);
        let mut details = serde_json::Map::new();
        if !original.is_null() {
            details.insert("original_details".to_string(), original);
        }
        error.details = Value::Object(details);
    }
    if let Some(details) = error.details.as_object_mut() {
        details.insert(key.to_string(), value);
    }
}

/// The bounded controller cause of a Cook whose durable recipe exists but
/// whose attempt never materialized a lifecycle record.
pub(super) fn materialization_primary_failure(
    cook_id: &str,
    run_id: &str,
    error: &Error,
    diagnostic: Value,
) -> AgentTaskCookPrimaryFailure {
    let excerpt = diagnostic
        .pointer("/deepest_cause/message")
        .or_else(|| diagnostic.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(error.message.as_str())
        .to_string();
    AgentTaskCookPrimaryFailure {
        schema: "homeboy/agent-task-cook-primary-failure/v1",
        provider_id: "controller".to_string(),
        operation: error.code.as_str().to_string(),
        phase: "controller".to_string(),
        exit_code: 1,
        stderr_excerpt: excerpt,
        evidence_ref: format!("homeboy://agent-task/cooks/{cook_id}/recipe"),
        next_action: AgentTaskCookRecoveryAction {
            action: "resume".to_string(),
            command: super::cook_recovery_command(run_id, &["recover", run_id]),
        },
        diagnostic: Some(diagnostic),
    }
}

/// [`agent_task_lifecycle::reconcile_status`] against an explicitly injected lifecycle
/// root.
///
/// The ambient `status()` is exactly this call with a store resolved from the
/// process environment, so the two agree on everything except which
/// installation they read — which is the only difference that matters on a
/// spine whose caller chose its own roots.
///
/// One asymmetry is worth naming rather than hiding: `reconcile_status_in_store` derives
/// its recipe store from `lifecycle_store.data_root()`, so a caller that passes
/// a recipe store rooted somewhere else still gets a recipe view derived from
/// the lifecycle root. That is not made worse here — the ambient form derived it
/// from the ambient root, which agreed with neither — and closing it means
/// giving `reconcile_status_in_store` both roots, which is its own change.
pub(super) fn rooted_status(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
    Ok(agent_task_lifecycle::reconcile_status_in_store(
        lifecycle_store,
        run_id,
        agent_task_lifecycle::AgentTaskStatusOptions::default(),
        true,
    )?
    .record)
}
