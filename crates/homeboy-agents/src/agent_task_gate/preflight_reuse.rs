//! Within one Cook, a passing Lab readiness preflight is reused (#20123).
//!
//! A Cook re-admits after a deferral and re-runs its gate preflights on every
//! admission retry and attempt. Each preflight is a Lab job that can wait for
//! an hour on a saturated Lab although it runs for seconds. A preflight that
//! passed for the same runner, toolchain requirements, package artifacts and
//! gate environment (including its required environment features) within
//! [`PREFLIGHT_REUSE_WINDOW`] is reused instead, and the reuse is recorded as
//! an artifact on the Cook's run. Outside a Cook scope nothing is reused.
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::placement::LabGateRequest;
use homeboy_core::{Error, Result};

// Baseline verdicts (including red) live in the observation store, not in
// the expiring Lab readiness cache. This scope supplies their workflow key.
thread_local! {
    static WORKFLOW_INSTANCE: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn workflow_instance(cook_id: &str) -> Option<String> {
    WORKFLOW_INSTANCE
        .with(|slot| slot.borrow().clone())
        .or_else(|| {
            std::env::var(homeboy_core::daemon::workflow_job::WORKFLOW_INSTANCE_ENV)
                .ok()
                .filter(|instance| !instance.is_empty())
        })
        .or_else(|| {
            homeboy_core::workflow::advance::foreach_item_instance(cook_id).map(str::to_owned)
        })
}

pub(crate) fn baseline_scope(cook_id: &str) -> serde_json::Value {
    match workflow_instance(cook_id) {
        Some(instance) => serde_json::json!({"instance": instance}),
        None => serde_json::json!({"cook": cook_id}),
    }
}

pub(crate) fn with_workflow_instance<T>(instance: Option<String>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WORKFLOW_INSTANCE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(WORKFLOW_INSTANCE.with(|slot| slot.replace(instance)));
    run()
}

/// How long a passing preflight stands for the Cook that ran it.
pub const PREFLIGHT_REUSE_WINDOW: Duration = Duration::from_secs(30 * 60);

/// Observation artifact kind recording a reused preflight on the Cook's run.
pub const PREFLIGHT_REUSE_ARTIFACT: &str = "agent_task_gate_preflight_reuse";

const PREFLIGHT_REUSE_SCHEMA: &str = "homeboy/lab-gate-preflight-reuse/v1";
const STORE: &str = "lab-gate-preflight-reuse";

#[derive(Clone)]
struct CookScope {
    cook_id: String,
    /// Observation database and run the reuse evidence is recorded on.
    evidence: Option<(PathBuf, String)>,
}

thread_local! {
    static SCOPE: RefCell<Option<CookScope>> = const { RefCell::new(None) };
}

/// Restores the previous Cook scope when dropped.
pub struct CookScopeGuard {
    previous: Option<CookScope>,
}

impl Drop for CookScopeGuard {
    fn drop(&mut self) {
        SCOPE.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

/// Bind the Lab preflights this thread runs to Cook `cook_id`, recording
/// reuse on `run_id` in the observation database at `observation`.
pub fn enter_cook_scope(cook_id: &str, evidence: Option<(PathBuf, String)>) -> CookScopeGuard {
    let scope = CookScope {
        cook_id: cook_id.to_string(),
        evidence,
    };
    CookScopeGuard {
        previous: SCOPE.with(|slot| slot.borrow_mut().replace(scope)),
    }
}

fn current() -> Option<CookScope> {
    SCOPE.with(|slot| slot.borrow().clone())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PassedPreflight {
    runner_id: String,
    requirement_sha256: String,
    passed_at_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CookPreflights {
    schema: String,
    cook_id: String,
    passed: Vec<PassedPreflight>,
}

/// The requirement set a readiness preflight judges. The candidate is not
/// part of it: one Cook preflights the same checkout on every retry.
fn requirement_identity(request: &LabGateRequest) -> Result<String> {
    let requirements = serde_json::json!({
        "runner_id": request.runner_id,
        "toolchains": request.toolchains,
        "package_artifacts": request.package_artifacts,
        "required_environment_features": request.required_environment_features,
        "environment": request.environment,
    });
    serde_json::to_vec(&requirements)
        .map(|bytes| {
            format!(
                "sha256:{}",
                homeboy_engine_primitives::content_hash::sha256_hex(&bytes)
            )
        })
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("encode preflight requirements".into()),
            )
        })
}

fn store_path(cook_id: &str) -> Result<PathBuf> {
    Ok(
        homeboy_core::paths::homeboy_data_store(STORE)?.join(format!(
            "{}.json",
            homeboy_engine_primitives::content_hash::sha256_hex(cook_id.as_bytes())
        )),
    )
}

fn load(cook_id: &str) -> Result<CookPreflights> {
    let path = store_path(cook_id)?;
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(CookPreflights::default());
    };
    // An unreadable record only costs a fresh preflight.
    Ok(serde_json::from_slice::<CookPreflights>(&bytes)
        .ok()
        .filter(|record| record.schema == PREFLIGHT_REUSE_SCHEMA && record.cook_id == cook_id)
        .unwrap_or_default())
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn fresh(passed: &PassedPreflight, now: u64) -> bool {
    now.saturating_sub(passed.passed_at_ms) < PREFLIGHT_REUSE_WINDOW.as_millis() as u64
}

/// Whether the current Cook already passed this preflight within the
/// freshness window. A reuse is recorded on the Cook's run.
pub(super) fn reuse(request: &LabGateRequest) -> Result<bool> {
    let Some(scope) = current() else {
        return Ok(false);
    };
    let identity = requirement_identity(request)?;
    let now = now_ms();
    let Some(passed) = load(&scope.cook_id)?
        .passed
        .into_iter()
        .find(|passed| passed.requirement_sha256 == identity && fresh(passed, now))
    else {
        return Ok(false);
    };
    let evidence = serde_json::json!({
        "schema": PREFLIGHT_REUSE_SCHEMA,
        "cook_id": scope.cook_id,
        "runner_id": passed.runner_id,
        "requirement_sha256": passed.requirement_sha256,
        "passed_at_ms": passed.passed_at_ms,
        "age_seconds": now.saturating_sub(passed.passed_at_ms) / 1000,
        "freshness_window_seconds": PREFLIGHT_REUSE_WINDOW.as_secs(),
        "lab_job_submitted": false,
    });
    homeboy_core::log_status!(
        "gate",
        "reused passing Lab preflight on {} from {}s ago; no Lab job submitted",
        passed.runner_id,
        now.saturating_sub(passed.passed_at_ms) / 1000
    );
    if let Some((observation, run_id)) = &scope.evidence {
        if let Err(error) = record_evidence(observation, run_id, evidence) {
            homeboy_core::log_status!("observe", "preflight reuse evidence failed: {}", error);
        }
    }
    Ok(true)
}

fn record_evidence(
    observation: &std::path::Path,
    run_id: &str,
    evidence: serde_json::Value,
) -> Result<()> {
    let store = homeboy_core::observation::ObservationStore::open_initialized_at(observation)?;
    let file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile()
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    serde_json::to_writer(file.as_file(), &evidence)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    store.record_artifact_with_metadata(run_id, PREFLIGHT_REUSE_ARTIFACT, file.path(), evidence)?;
    Ok(())
}

/// Remember a passing preflight for the current Cook. Best effort: a record
/// that cannot be written only costs a fresh preflight next time.
pub(super) fn record_pass(request: &LabGateRequest) {
    let Some(scope) = current() else {
        return;
    };
    let result = (|| -> Result<()> {
        let identity = requirement_identity(request)?;
        let now = now_ms();
        let mut record = load(&scope.cook_id)?;
        record.schema = PREFLIGHT_REUSE_SCHEMA.to_string();
        record.cook_id = scope.cook_id.clone();
        record
            .passed
            .retain(|passed| passed.requirement_sha256 != identity && fresh(passed, now));
        record.passed.push(PassedPreflight {
            runner_id: request.runner_id.clone(),
            requirement_sha256: identity,
            passed_at_ms: now,
        });
        let path = store_path(&scope.cook_id)?;
        if let Some(parent) = path.parent() {
            homeboy_engine_primitives::local_files::create_dir_all_durably(parent)?;
        }
        let bytes = serde_json::to_vec(&record)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        homeboy_engine_primitives::local_files::write_file_atomic(
            &path,
            bytes,
            "record passing Lab preflight",
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        homeboy_core::log_status!("gate", "preflight reuse record failed: {}", error);
    }
}
