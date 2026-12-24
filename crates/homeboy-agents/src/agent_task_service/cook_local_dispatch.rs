//! Local Cook provider attempts queue beside deterministic gates, on their
//! own slot limit.

use super::cook::*;
use crate::agent_task_gate::{lab_admission_owner, lab_parent_job_id};
use homeboy_core::lab_capacity::{
    gate_weight::GateWeight, LabPriority, LAB_BUDGET_ENV, LAB_PRIORITY_ENV,
};
use homeboy_core::local_gate_admission::{
    LocalGateClaim, LocalGatePermit, LocalGateQueueObservation, LocalWorkKind, Registry,
};

/// Durable progress phase for a Cook waiting for local capacity.
pub const LOCAL_DISPATCH_QUEUED_PHASE: &str = "queued_local_pressure";

/// Hold an agent slot only for the provider attempt, never across its gates.
/// Every attempt admitted here runs on this host, so a host that denies local
/// placement refuses it before the provider starts, whichever command or
/// recovery step dispatched it (#20972).
pub(super) fn admit_local_provider_attempt(
    lifecycle_store: &AgentTaskLifecycleStore,
    observer: Option<&CookProgressObserver<'_>>,
    cook_id: &str,
    run_id: &str,
    attempt: u32,
    timeout: Duration,
) -> Result<Option<LocalGatePermit>> {
    crate::agent_task_provider::enforce_agent_task_local_execution_policy(
        homeboy_core::placement_policy::local_denial().as_ref(),
        None,
    )
    .map_err(|error| with_pre_execution_phase(error, "local_dispatch_admission"))?;
    // Unit tests that exercise real admission bind a deterministic load reading.
    #[cfg(test)]
    if std::env::var_os(homeboy_core::host_load::TEST_LOAD_AVERAGES_ENV).is_none() {
        return Ok(None);
    }
    let admission = || {
        let permit =
            Registry::in_data_root(&lifecycle_store.data_root())?.enqueue(LocalGateClaim {
                owner: lab_admission_owner(cook_id),
                cook_id: cook_id.into(),
                run_id: Some(run_id.into()),
                kind: LocalWorkKind::Agent,
                gate: "provider".into(),
                priority: LabPriority::from_env_value(
                    std::env::var(LAB_PRIORITY_ENV).ok().as_deref(),
                ),
                budget: std::env::var(LAB_BUDGET_ENV)
                    .ok()
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .filter(|seconds| *seconds > 0)
                    .map(Duration::from_secs)
                    .or(Some(timeout)),
                daemon_job: lab_parent_job_id(),
                weight: GateWeight::derive(&[], Some(1), homeboy_core::host_load::host_cpu_count()),
            })?;
        let mut last = None::<(String, std::time::Instant)>;
        let decision = permit.wait_with_recheck(
            || {
                super::cook_spine::provider_lookup_cancelled(lifecycle_store, cook_id, run_id)
                    || crate::agent_task_timeout::expired_cook_deadline().is_some()
            },
            |reason, poll| {
                if last.as_ref().is_some_and(|(prior, at)| {
                    prior == reason && at.elapsed() < Duration::from_secs(5)
                }) {
                    return Ok(());
                }
                let mut wait = permit.waiting();
                if wait.is_object() {
                    wait["next_attempt_at"] = serde_json::json!(chrono::Utc::now() + poll);
                    let detail = wait["hold"]["detail"].as_str().unwrap_or(reason);
                    if let Err(error) = report_cook_progress_with_evidence(
                        lifecycle_store,
                        observer,
                        cook_id,
                        run_id,
                        LOCAL_DISPATCH_QUEUED_PHASE,
                        attempt,
                        Some(detail),
                        serde_json::json!({"local_dispatch_wait": wait}),
                    ) {
                        homeboy_core::log_status!(
                            "cook",
                            "local dispatch wait not recorded: {}",
                            error
                        );
                    }
                }
                last = Some((reason.to_owned(), std::time::Instant::now()));
                Ok(())
            },
            None::<fn(LocalGateQueueObservation) -> Option<()>>,
        )?;
        if matches!(decision, std::ops::ControlFlow::Continue(Some(_))) {
            Ok(Some(permit))
        } else {
            Err(Error::internal_unexpected(
                "Cook cancelled or deadline expired while waiting for local admission",
            ))
        }
    };
    admission().map_err(|error| with_pre_execution_phase(error, "local_dispatch_admission"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #20972: no command refuses a recovery step up front, so the local
    /// provider attempt it reaches must refuse a denying host itself.
    #[test]
    fn denying_host_refuses_a_local_provider_attempt() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let policy = home.path().join("policy.json");
            std::fs::write(&policy, r#"{"placement":{"local":"denied"}}"#).unwrap();
            let _policy = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::placement_policy::HOST_POLICY_PATH_ENV,
                &policy,
            );
            let error = admit_local_provider_attempt(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                None,
                "cook",
                "cook-attempt-2",
                2,
                Duration::from_secs(1),
            )
            .err()
            .expect("a denying host runs no provider attempt");
            assert_eq!(
                error.code,
                homeboy_core::ErrorCode::PlacementLocalDeniedByHost
            );
        });
    }
}
