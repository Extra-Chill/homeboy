//! Durable, versioned input boundary for cook continuation scheduling.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{cook_attempt_request, cook_attempt_transport, CookDispatcherResolver};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::agent_task_lifecycle;

/// Error detail naming a controller that lost the race to drive a Cook.
const COOK_DRIVER_CONTENTION_DETAIL: &str = "cook_driver_contention";

/// Whether error `details` say another live controller drives the Cook. The
/// loser of that race exits without writing any Cook state; the live
/// controller owns the outcome (#19709).
pub(crate) fn is_cook_driver_contention(details: &Value) -> bool {
    details[COOK_DRIVER_CONTENTION_DETAIL].is_object()
}
use crate::agent_task_lifecycle::{CookContinuation, CookContinuationStage, CookContinuationWork};
use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskPlan};
use crate::agent_task_service::cook::{
    AgentTaskCookAttemptDispatcher, CookDisposition, CookFinalization, CookIdentity,
    CookProviderTransport, CookRequest, CookRetryPolicy, CookWorkspace,
};
use homeboy_core::command_invocation::CommandInvocation;
use homeboy_core::daemon::orchestration::WorkIntentReceipt;

use homeboy_core::{paths, Error, Result};

/// Cook driver locks this process holds, keyed by lock path: the owning
/// thread, a reentrancy count, and the open file that keeps the OS lock alive.
type HeldCookDrivers = std::collections::HashMap<PathBuf, (std::thread::ThreadId, usize, File)>;

fn held_cook_drivers() -> &'static std::sync::Mutex<HeldCookDrivers> {
    static HELD: std::sync::OnceLock<std::sync::Mutex<HeldCookDrivers>> =
        std::sync::OnceLock::new();
    HELD.get_or_init(Default::default)
}

/// Ownership of driving one Cook; released when the last guard drops.
#[derive(Debug)]
pub(crate) struct CookDriverGuard {
    key: PathBuf,
}

impl Drop for CookDriverGuard {
    fn drop(&mut self) {
        let mut held = held_cook_drivers().lock().expect("cook driver registry");
        if let Some(entry) = held.get_mut(&self.key) {
            entry.1 -= 1;
            if entry.1 == 0 {
                if let Some((_, _, file)) = held.remove(&self.key) {
                    // Release explicitly rather than by closing the file.
                    // The advisory lock belongs to the open file description,
                    // and a subprocess forked by any other thread of this
                    // process (a daemon job, a gate, a concurrent test)
                    // shares that description until it execs or exits. Close
                    // alone would leave the Cook "driven" for that window;
                    // an explicit unlock releases it for every duplicate.
                    let _ = file.unlock();
                }
            }
        }
    }
}

pub const COOK_RECIPE_SCHEMA: &str = "homeboy/agent-task-cook-recipe/v1";

type TerminalCookScheduler = Arc<dyn Fn(&Value) -> Result<WorkIntentReceipt> + Send + Sync>;

fn terminal_cook_scheduler() -> &'static std::sync::OnceLock<TerminalCookScheduler> {
    static SCHEDULER: std::sync::OnceLock<TerminalCookScheduler> = std::sync::OnceLock::new();
    &SCHEDULER
}

pub fn register_terminal_cook_scheduler(schedule: TerminalCookScheduler) {
    let _ = terminal_cook_scheduler().set(schedule);
}

pub fn schedule_terminal_cook_continuation(request: &Value) -> Result<WorkIntentReceipt> {
    terminal_cook_scheduler()
        .get()
        .ok_or_else(|| Error::internal_unexpected("terminal Cook scheduler is not registered"))?(
        request,
    )
}
// Base capture reaches the network while holding this lock. It must always
// surface a wedged peer rather than inherit an operator-configured unbounded
// config-lock wait.
const WORKSPACE_BASE_CAPTURE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// Durable Cook storage bound to explicit filesystem roots.
#[derive(Clone, Debug)]
pub struct CookRecipeStore {
    roots: paths::PathRoots,
}

/// Result of publishing Cook's initial durable recipe.
///
/// `created` is elected by the exclusive recipe write, not by a caller's
/// observation of the store before it starts materializing an attempt.
pub struct InitialRecipeMaterialization {
    pub recipe: AgentTaskCookRecipe,
    pub created: bool,
}

impl InitialRecipeMaterialization {
    pub(crate) fn reused(recipe: AgentTaskCookRecipe) -> Self {
        Self {
            recipe,
            created: false,
        }
    }
}

impl CookRecipeStore {
    pub fn new(roots: paths::PathRoots) -> Self {
        Self { roots }
    }

    pub fn from_environment() -> Result<Self> {
        Ok(Self::new(paths::PathRoots::from_environment()?))
    }

    /// Bind Cook storage to a self-contained data root, deriving its config
    /// root exactly as [`agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root`]
    /// does, so both stores agree on the roots that hold their records.
    pub fn from_data_root(data: PathBuf) -> Self {
        Self::new(
            agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(data)
                .roots()
                .clone(),
        )
    }

    /// Bind Cook storage to the current installation's roots.
    pub fn from_current_data_root() -> Result<Self> {
        Self::from_environment()
    }

    /// Bind Cook storage to the roots of the lifecycle store that owns its
    /// attempts, so recipe and record writes serialize on one lifecycle lock.
    pub fn for_lifecycle_store(
        lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Self {
        Self::new(lifecycle_store.roots().clone())
    }

    pub fn roots(&self) -> &paths::PathRoots {
        &self.roots
    }

    pub fn data_root(&self) -> PathBuf {
        self.roots.data().to_path_buf()
    }

    /// The lifecycle store for this Cook's attempt records.
    ///
    /// It is built from this store's full roots, never re-derived from the data
    /// root alone: a data-root-derived store locks a different config root than
    /// the one every other writer of these records holds, so its writes would
    /// race theirs.
    pub fn lifecycle_store(&self) -> agent_task_lifecycle::AgentTaskLifecycleStore {
        agent_task_lifecycle::AgentTaskLifecycleStore::new(self.roots.clone())
    }

    fn recipe_root(&self) -> PathBuf {
        self.roots.data().join("agent-task-cooks")
    }

    fn recipe_path(&self, cook_id: &str) -> PathBuf {
        self.recipe_root()
            .join(paths::sanitize_path_segment(cook_id))
            .join("recipe.json")
    }

    pub(crate) fn ci_path(&self, cook_id: &str) -> PathBuf {
        self.recipe_path(cook_id).with_file_name("ci.json")
    }

    fn driver_lock_path(&self, cook_id: &str) -> PathBuf {
        self.recipe_path(cook_id).with_file_name("driver.lock")
    }

    /// Take exclusive ownership of driving one Cook (#15566).
    ///
    /// Exactly one controller may advance a Cook at a time: a foreground
    /// supervisor, a detached child, a continuation consumer or a
    /// `agent-task recover`. Attempt custody isn't a mission-wide lock: a
    /// continuation scheduler can otherwise drive a Cook beside its live
    /// supervisor and double-dispatch a gate fix (#15562).
    ///
    /// The lock is an OS advisory lock on one file per Cook, so it needs no
    /// renewal, cannot outlive its holder, and cannot be fooled by PID reuse.
    /// Ownership is reentrant on the owning thread, so nested calls made by
    /// the driver itself keep driving. Another thread is another controller
    /// even in the same process — daemon jobs run as threads — and is refused
    /// exactly like another process.
    ///
    /// `Ok(None)` means another live controller holds it.
    pub(crate) fn try_acquire_cook_driver(&self, cook_id: &str) -> Result<Option<CookDriverGuard>> {
        use fs4::fs_std::FileExt;

        let key = self.driver_lock_path(cook_id);
        {
            let mut held = held_cook_drivers().lock().expect("cook driver registry");
            if let Some(entry) = held.get_mut(&key) {
                if entry.0 != std::thread::current().id() {
                    return Ok(None);
                }
                entry.1 += 1;
                return Ok(Some(CookDriverGuard { key }));
            }
        }
        let parent = key.parent().expect("driver lock has parent");
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(error.to_string(), Some(parent.display().to_string()))
        })?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&key)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(key.display().to_string()))
            })?;
        match file.try_lock_exclusive() {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(key.display().to_string()),
                ))
            }
        }
        // Diagnostic only; the lock, not this content, is the authority.
        let _ = file.set_len(0);
        let _ = write!(file, "{}", std::process::id());
        held_cook_drivers()
            .lock()
            .expect("cook driver registry")
            .insert(key.clone(), (std::thread::current().id(), 1, file));
        Ok(Some(CookDriverGuard { key }))
    }

    /// Whether any controller, including the calling thread, drives `cook_id`.
    pub(crate) fn cook_driver_held(&self, cook_id: &str) -> Result<bool> {
        let key = self.driver_lock_path(cook_id);
        if held_cook_drivers()
            .lock()
            .expect("cook driver registry")
            .contains_key(&key)
        {
            return Ok(true);
        }
        Ok(self.foreign_cook_driver(cook_id)?.is_some())
    }

    /// The PID of another controller currently driving `cook_id` (another
    /// process, or another thread of this one), or `None` when nobody else
    /// drives it. Never takes ownership.
    pub(crate) fn foreign_cook_driver(&self, cook_id: &str) -> Result<Option<String>> {
        use fs4::fs_std::FileExt;

        let key = self.driver_lock_path(cook_id);
        if let Some((owner, _, _)) = held_cook_drivers()
            .lock()
            .expect("cook driver registry")
            .get(&key)
        {
            return Ok(
                (*owner != std::thread::current().id()).then(|| std::process::id().to_string())
            );
        }
        if !key.exists() {
            return Ok(None);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&key)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(key.display().to_string()))
            })?;
        match file.try_lock_exclusive() {
            Ok(true) => {
                let _ = file.unlock();
                Ok(None)
            }
            Ok(false) => Ok(Some(fs::read_to_string(&key).unwrap_or_default())),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Ok(Some(fs::read_to_string(&key).unwrap_or_default()))
            }
            Err(error) => Err(Error::internal_io(
                error.to_string(),
                Some(key.display().to_string()),
            )),
        }
    }

    /// The refusal a controller returns when it loses the race to drive
    /// `cook_id` to another live controller (#19709). The Cook belongs to the
    /// winner, so this is never a Cook failure: see
    /// [`is_cook_driver_contention`].
    pub(crate) fn cook_driver_contention(&self, cook_id: &str) -> Result<Error> {
        let owner = self.foreign_cook_driver(cook_id)?.unwrap_or_default();
        let owner = owner.trim();
        let mut error = Error::validation_invalid_argument(
            "cook_id",
            format!(
                "Cook is already being driven by another live controller (pid {}); refusing to drive it concurrently",
                if owner.is_empty() { "unknown" } else { owner }
            ),
            Some(cook_id.to_string()),
            Some(vec![format!(
                "Watch it with `homeboy agent-task status {cook_id}` instead of starting a second controller."
            )]),
        )
        .with_retryable(true);
        error.details[COOK_DRIVER_CONTENTION_DETAIL] = serde_json::json!({
            "cook_id": cook_id,
            (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): owner.parse::<u32>().ok(),
        });
        Ok(error)
    }

    /// Serialize the bounded base capture transaction for one durable recipe.
    /// Advisory lock ownership is tied to this open file, so the operating
    /// system releases it if the controller process exits before completing
    /// either persistence step.
    pub(crate) fn with_workspace_base_capture_lock<T>(
        &self,
        cook_id: &str,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_workspace_base_capture_lock_for(
            cook_id,
            WORKSPACE_BASE_CAPTURE_LOCK_TIMEOUT,
            operation,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_workspace_base_capture_lock_for_test<T>(
        &self,
        cook_id: &str,
        timeout: Duration,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_workspace_base_capture_lock_for(cook_id, timeout, operation)
    }

    fn with_workspace_base_capture_lock_for<T>(
        &self,
        cook_id: &str,
        timeout: Duration,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let lock_path = self
            .recipe_path(cook_id)
            .with_file_name("workspace-base-capture.lock");
        let parent = lock_path.parent().expect("recipe lock has parent");
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(error.to_string(), Some(parent.display().to_string()))
        })?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("open Cook workspace base capture lock".to_string()),
                )
            })?;
        lock_workspace_base_capture(&lock, &lock_path, timeout)?;
        let _lock = lock;
        operation()
    }

    fn supersession_path(&self, cook_id: &str) -> PathBuf {
        self.recipe_path(cook_id)
            .with_file_name("supersession.json")
    }

    pub fn persist_recipe(&self, recipe: &AgentTaskCookRecipe) -> Result<()> {
        validate_recipe(recipe)?;
        let path = self.recipe_path(&recipe.cook_id);
        fs::create_dir_all(path.parent().expect("recipe path has parent")).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        homeboy_core::engine::local_files::write_json_file_owner_only(&path, recipe)
    }

    pub fn load_recipe(&self, cook_id: &str) -> Result<AgentTaskCookRecipe> {
        load_recipe_at(self.recipe_path(cook_id), cook_id)
    }

    pub fn recipe_exists(&self, cook_id: &str) -> bool {
        self.recipe_path(cook_id).exists()
    }

    /// The run that superseded attempt `run_id` of `cook_id`: the replacement
    /// its recipe records for it
    /// ([`super::cook_lineage::replacement_successor`]), or the later attempt
    /// the Cook now continues from, whatever its lineage (#21187). A later
    /// attempt supersedes only once it carries the Cook, so one that never
    /// started leaves this attempt responsible for the Cook and its alert.
    pub fn superseding_attempt(&self, cook_id: &str, run_id: &str) -> Option<String> {
        if !self.recipe_exists(cook_id) {
            return None;
        }
        let recipe = self.load_recipe(cook_id).ok()?;
        if let Some(replacement) =
            super::cook_lineage::replacement_successor(&recipe.attempts, run_id)
        {
            return Some(replacement.to_string());
        }
        let position = |run_id: &str| {
            recipe
                .attempts
                .iter()
                .position(|attempt| attempt.run_id == run_id)
        };
        let own = position(run_id)?;
        if own + 1 == recipe.attempts.len() {
            return None;
        }
        let subject =
            resolve_cook_continuation_in_store(self, &self.lifecycle_store(), cook_id, &[]).ok()?;
        (position(&subject.run_id)? > own && attempt_carries_cook(subject.record.as_ref()?))
            .then_some(subject.run_id)
    }

    /// The recipe of the Cook that owns attempt `run_id`, read from that one
    /// Cook. The owner is the run record's `cook_id()`, else the Cook
    /// encoded in a structural `{cook_id}-attempt-{n}-{suffix}` id. The recipe
    /// must still declare the attempt. The recipe writers stamp the owner on
    /// every attempt they declare, so a run that names no declaring Cook
    /// belongs to none.
    ///
    /// `record` is `run_id`'s lifecycle record when the caller already read
    /// it; `None` reads it here, so each caller reads the record at most once
    /// (#20473).
    pub fn load_recipe_for_attempt(
        &self,
        run_id: &str,
        record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    ) -> Result<Option<AgentTaskCookRecipe>> {
        let read_record;
        let record = match record {
            Some(record) => Some(record),
            None => {
                read_record = self.lifecycle_store().read_record(run_id).ok();
                read_record.as_ref()
            }
        };
        let stamped = record.and_then(|record| record.cook_id().map(str::to_string));
        let structural =
            agent_task_lifecycle::canonical_control_plane_identities_for_run(run_id, None)
                .ok()
                .flatten()
                .map(|identities| identities.mission.as_str().to_string());
        let Some(cook_id) = stamped
            .into_iter()
            .chain(structural)
            .find(|cook_id| self.recipe_exists(cook_id))
        else {
            return Ok(None);
        };
        let recipe = self.load_recipe(&cook_id)?;
        Ok(recipe
            .attempts
            .iter()
            .any(|attempt| attempt.run_id == run_id)
            .then_some(recipe))
    }

    /// Replace the declared commands without changing the attempt or its candidate.
    pub(crate) fn amend_gate_policy(
        &self,
        cook_id: &str,
        inputs: &super::CookRegateInputs,
        reason: &str,
    ) -> Result<Value> {
        let _driver = self.try_acquire_cook_driver(cook_id)?.ok_or_else(|| {
            Error::invalid_argument_for(
                "verify",
                format!("another controller is driving this Cook; wait with `homeboy agent-task status {cook_id} --watch`"),
                cook_id,
            )
        })?;
        recover_pending_supersession(self, cook_id)?;
        let mut recipe = self.load_recipe(cook_id)?;
        let gates = inputs.recipe_gates(&recipe)?;
        let old = recipe.gate_policy["verify"].clone();
        let new = serde_json::json!(gates.verify);
        let mut amendments = recipe.gate_policy["amendments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut policy = serde_json::to_value(&gates)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        // Placement and supervision overrides are specific to this regate.
        for field in [
            "gate_environment",
            "gate_timeout_seconds",
            "gate_no_progress_timeout_seconds",
        ] {
            if let Some(value) = recipe.gate_policy.get(field) {
                policy[field] = value.clone();
            } else if let Some(object) = policy.as_object_mut() {
                object.remove(field);
            }
        }
        if policy == {
            let mut previous = recipe.gate_policy.clone();
            previous
                .as_object_mut()
                .expect("gate policy object")
                .remove("amendments");
            previous
        } {
            return Ok(amendments.last().cloned().unwrap_or(Value::Null));
        }
        let amendment = serde_json::json!({
            "old_commands": old,
            "new_commands": new,
            "recorded_at": chrono::Utc::now().to_rfc3339(),
            "reason": reason,
        });
        amendments.push(amendment.clone());
        policy["amendments"] = Value::Array(amendments);
        recipe.gate_policy = policy;
        self.persist_recipe(&recipe)?;
        Ok(amendment)
    }

    /// Record the operator's title in the same recipe field read by normal
    /// publication. This does not change any provider or gate inputs.
    pub(super) fn record_recovery_publication_title(
        &self,
        cook_id: &str,
        title: &str,
    ) -> Result<()> {
        let _driver = self.try_acquire_cook_driver(cook_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "title",
                "another controller is driving this Cook",
                Some(cook_id.to_string()),
                None,
            )
        })?;
        recover_pending_supersession(self, cook_id)?;
        let mut recipe = self.load_recipe(cook_id)?;
        recipe.finalization["title"] = Value::String(title.to_string());
        self.persist_recipe(&recipe)
    }

    /// Correct a stopped Cook's gate before any provider work, using the same
    /// durable recipe supersession as initial admission. Retry remains the owner
    /// of successor reservation, lineage and budget.
    pub(crate) fn correct_pre_provider_gates(
        &self,
        cook_id: &str,
        mut gates: crate::agent_task_gate::VerifyGateOptions,
        preflight: bool,
    ) -> Result<()> {
        if !preflight {
            recover_pending_supersession(self, cook_id)?;
        }
        let recipe = self.load_recipe(cook_id)?;
        if reached_freeze_boundary_in_store(&self.lifecycle_store(), &recipe)?.is_some() {
            return Err(Error::validation_invalid_argument(
                "verify",
                "Cook gate correction requires a pre-provider failure",
                Some(cook_id.to_string()),
                None,
            ));
        }
        // Corrected commands do not restate the Cook's publication choices.
        gates.withhold_gate_output = recipe.withholds_gate_output();
        gates.moved_target = recipe.moved_target();
        let mut replacement = recipe.clone();
        replacement.gate_policy = serde_json::to_value(gates)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let mismatches = recipe_mismatch_fields(&recipe, &replacement);
        ensure_correction_is_safe_in_store(
            &self.lifecycle_store(),
            &recipe,
            &replacement,
            &mismatches,
        )?;
        validate_recipe(&replacement)?;
        if !preflight && !mismatches.is_empty() {
            let supersession = AgentTaskCookRecipeSupersession {
                schema: SUPERSESSION_SCHEMA.to_string(),
                previous: recipe,
                replacement,
                changed_fields: mismatches.into_iter().map(str::to_string).collect(),
            };
            write_supersession(self, &supersession)?;
            complete_supersession(self, &supersession)?;
        }
        Ok(())
    }

    pub fn persist_initial_recipe(&self, options: &CookRequest) -> Result<AgentTaskCookRecipe> {
        self.persist_initial_recipe_with_outcome(options)
            .map(|materialization| materialization.recipe)
    }

    pub(crate) fn persist_initial_recipe_with_outcome(
        &self,
        options: &CookRequest,
    ) -> Result<InitialRecipeMaterialization> {
        recover_pending_supersession(self, &options.identity.cook_id)?;
        let mut recipe = initial_recipe(options)?;
        validate_recipe(&recipe)?;
        let recipe_existed_before_admission = self.recipe_exists(&recipe.cook_id);
        if let Some(existing) = compatible_existing_recipe(self, &recipe)? {
            return Ok(InitialRecipeMaterialization {
                recipe: existing,
                created: false,
            });
        }
        if self.recipe_exists(&recipe.cook_id) {
            let existing = self.load_recipe(&recipe.cook_id)?;
            if !recipe_existed_before_admission {
                let mut error = Error::validation_invalid_argument(
                    "cook_recipe",
                    "concurrent Cook creation conflicts with the durable recipe",
                    Some(recipe.cook_id),
                    None,
                );
                error.details["concurrent_cook_creation_loser"] = serde_json::Value::Bool(true);
                return Err(error);
            }
            let mismatches = recipe_mismatch_fields(&existing, &recipe);
            let lifecycle_store = self.lifecycle_store();
            ensure_correction_is_safe_in_store(&lifecycle_store, &existing, &recipe, &mismatches)?;
            let requested_attempt = recipe.attempts.pop().expect("validated recipe has attempt");
            let next_attempt = existing
                .attempts
                .iter()
                .map(|attempt| attempt.attempt)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            recipe.attempts = existing.attempts.clone();
            let previous = existing.attempts.last().expect("validated previous recipe");
            if requested_attempt.run_id != previous.run_id
                || !initial_attempt_inputs_match(previous, &requested_attempt)
            {
                recipe.attempts.push(AgentTaskCookRecipeAttempt {
                    attempt: next_attempt,
                    lineage: Some(super::cook_lineage::CookAttemptLineage::replacement(
                        &previous.run_id,
                    )),
                    ..requested_attempt
                });
            }
            recipe.sensitive_mappings = recipe
                .attempts
                .iter()
                .map(|attempt| sensitive_mappings(&attempt.plan))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            recipe.sensitive_mappings.sort();
            recipe.sensitive_mappings.dedup();
            validate_recipe(&recipe)?;
            let supersession = AgentTaskCookRecipeSupersession {
                schema: SUPERSESSION_SCHEMA.to_string(),
                previous: existing,
                replacement: recipe.clone(),
                changed_fields: mismatches
                    .iter()
                    .map(|field| (*field).to_string())
                    .collect(),
            };
            write_supersession(self, &supersession)?;
            complete_supersession(self, &supersession)?;
            return Ok(InitialRecipeMaterialization {
                recipe,
                created: false,
            });
        }
        #[cfg(feature = "test-support")]
        homeboy_core::test_support::wait_at_file_gate("HOMEBOY_TEST_COOK_RECIPE_SAVE_GATE")?;
        // Cancellation commits under this same lock, so either the cancel is
        // visible here and no recipe is saved, or the recipe was saved first
        // and the cancelled parent already answers for it (#21148).
        let lifecycle_store = self.lifecycle_store();
        if lifecycle_store.with_store_lock(|| {
            lifecycle_store.require_detached_cook_handoff_fence_open(&recipe.cook_id)?;
            persist_recipe_exclusively(self, &recipe)
        })? {
            #[cfg(feature = "test-support")]
            homeboy_core::test_support::wait_at_file_gate("HOMEBOY_TEST_COOK_RECIPE_SAVED_GATE")?;
            return Ok(InitialRecipeMaterialization {
                recipe,
                created: true,
            });
        }
        // Another controller won creation after our read. Its immutable recipe is
        // authoritative: a concurrent loser may reuse it only when compatible,
        // never enter the normal correction/supersession path.
        let winner = self.load_recipe(&recipe.cook_id)?;
        if recipe_mismatch_fields(&winner, &recipe).is_empty() {
            return Ok(InitialRecipeMaterialization::reused(winner));
        }
        let mut error = Error::validation_invalid_argument(
            "cook_recipe",
            "concurrent Cook creation conflicts with the durable recipe",
            Some(recipe.cook_id),
            None,
        );
        error.details["concurrent_cook_creation_loser"] = serde_json::Value::Bool(true);
        Err(error)
    }

    /// Append an attempt. A remediation's lineage is read from the provenance its
    /// plan carries; use [`CookRecipeStore::record_recipe_retry_attempt`] for a
    /// lifecycle retry, whose plan says nothing about where it came from.
    pub fn record_recipe_attempt(
        &self,
        cook_id: &str,
        attempt: u32,
        run_id: &str,
        plan: &AgentTaskPlan,
    ) -> Result<AgentTaskCookRecipe> {
        record_recipe_attempt_with_lineage_in_store(
            self,
            cook_id,
            attempt,
            run_id,
            plan,
            super::cook_lineage::plan_lineage(plan),
        )
    }

    /// Append a lifecycle retry of `source_run_id`, recording that lineage.
    pub(crate) fn record_recipe_retry_attempt(
        &self,
        cook_id: &str,
        attempt: u32,
        run_id: &str,
        plan: &AgentTaskPlan,
        source_run_id: &str,
    ) -> Result<AgentTaskCookRecipe> {
        record_recipe_attempt_with_lineage_in_store(
            self,
            cook_id,
            attempt,
            run_id,
            plan,
            Some(super::cook_lineage::CookAttemptLineage::retry(
                source_run_id,
            )),
        )
    }

    pub fn record_recipe_attempt_replacement(
        &self,
        cook_id: &str,
        replaced_run_id: &str,
        replacement_run_id: &str,
    ) -> Result<AgentTaskCookRecipe> {
        let plan = self
            .load_recipe(cook_id)?
            .attempts
            .last()
            .map(|attempt| attempt.plan.clone())
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "cook_recipe.attempts",
                    "durable cook recipe has no attempt to replace",
                    Some(cook_id.to_string()),
                    None,
                )
            })?;
        record_recipe_attempt_replacement_in_store_with_plan(
            self,
            cook_id,
            replaced_run_id,
            replacement_run_id,
            &plan,
        )
    }

    pub(crate) fn record_recipe_attempt_replacement_with_plan(
        &self,
        cook_id: &str,
        replaced_run_id: &str,
        replacement_run_id: &str,
        plan: &AgentTaskPlan,
    ) -> Result<AgentTaskCookRecipe> {
        record_recipe_attempt_replacement_in_store_with_plan(
            self,
            cook_id,
            replaced_run_id,
            replacement_run_id,
            plan,
        )
    }

    /// Publish continuation work for a terminal attempt the recipe declares.
    pub fn enqueue_terminal_continuation(&self, cook_id: &str, run_id: &str) -> Result<bool> {
        enqueue_lifecycle_continuation(self, cook_id, run_id)
    }

    /// Make the terminal continuation a recovery `Continue` step names
    /// claimable before its handler runs (#17494).
    ///
    /// A terminal attempt whose provider work ended (`Succeeded` or
    /// `CandidateRecoverable`) still owes its remaining phases. When no
    /// continuation was ever scheduled for it (a provider liveness timeout can
    /// stop the attempt before the terminal projection enqueues one), the
    /// handler would find nothing to claim and report a no-op. Every other
    /// state is left to the handler unchanged.
    pub(crate) fn schedule_recovery_continuation(&self, cook_id: &str, run_id: &str) -> Result<()> {
        let lifecycle_store = self.lifecycle_store();
        if !lifecycle_store.record_exists(run_id)? {
            return Ok(());
        }
        let record = lifecycle_store.read_record(run_id)?;
        let state = agent_task_lifecycle::CookRunState::of(&record);
        if !state.recoverable && state.phase != agent_task_lifecycle::CookRunPhase::Succeeded {
            return Ok(());
        }
        if continuation_state(record.cook_continuation_work()) != CookContinuationState::Absent {
            return Ok(());
        }
        enqueue_lifecycle_continuation(self, cook_id, run_id)?;
        Ok(())
    }

    /// Rearm a terminally failed continuation whose attempt already holds a
    /// verified, unpublished candidate (#20960).
    ///
    /// The candidate's gates passed and their verdict is recorded, so the
    /// owed work is publication: the next pass loads that recorded promotion
    /// instead of re-running gates. One automatic rearm per attempt, with a
    /// fresh retry budget; a second failure stops for the operator. Returns
    /// whether the continuation is pending again.
    pub fn rearm_verified_terminal_continuation(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> Result<bool> {
        if self.superseding_attempt(cook_id, run_id).is_some() {
            return Ok(false);
        }
        let mut rearmed = false;
        self.lifecycle_store()
            .advance_cook_continuation(run_id, |record, continuation, _| {
                rearmed = record.state().is_terminal()
                    && super::cook_promotion::verified_unpublished_candidate(record)
                    && update_continuation_work(continuation, |work| {
                        if work.cook_id != cook_id
                            || !matches!(work.stage, CookContinuationStage::Failed { .. })
                            || work.verified_rearms >= MAX_VERIFIED_CONTINUATION_REARMS
                        {
                            return false;
                        }
                        work.stage = CookContinuationStage::Pending {
                            next_attempt_at: None,
                            diagnostic: None,
                        };
                        work.retries = 0;
                        work.verified_rearms += 1;
                        true
                    });
                rearmed
            })?;
        Ok(rearmed)
    }

    /// Settle the continuations a terminal Cook pass made redundant.
    ///
    /// A pass that reached its terminal phase ran the remaining phases of
    /// every attempt it drove inline: a live driver owns the Cook, so the
    /// continuation each terminal attempt enqueued stayed pending for that
    /// driver (#15566). Nothing is left for them to run, and a pending
    /// continuation keeps the Cook unsettled for everyone who waits on it.
    /// Operator feedback no attempt has consumed still owes a pass, so its
    /// continuation stays pending.
    pub(crate) fn settle_continuations_driven_inline(&self, cook_id: &str) -> Result<()> {
        let lifecycle_store = self.lifecycle_store();
        if crate::agent_task_feedback::has_new_feedback(&lifecycle_store, cook_id) {
            return Ok(());
        }
        for attempt in self.load_recipe(cook_id)?.attempts {
            if !lifecycle_store.record_exists(&attempt.run_id)? {
                continue;
            }
            lifecycle_store.advance_cook_continuation(
                &attempt.run_id,
                |record, continuation, _| {
                    record.state().is_terminal()
                        && update_continuation_work(continuation, |work| {
                            if !matches!(work.stage, CookContinuationStage::Pending { .. }) {
                                return false;
                            }
                            apply_continuation_decision(work, ContinuationDecision::Complete);
                            true
                        })
                },
            )?;
        }
        Ok(())
    }

    pub fn claim_continuation_for(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> Result<Option<ClaimedCookContinuation>> {
        claim_lifecycle_continuation_for(self, cook_id, run_id)
    }

    /// Claim for a daemon-scheduled consumer. Unlike
    /// [`Self::claim_continuation_for`], this honors the retry deadline a
    /// retryable failure recorded, so automatic retries are spaced instead of
    /// exhausting the budget in one burst (#15831).
    pub fn claim_scheduled_continuation_for(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> Result<ScheduledContinuationClaim> {
        claim_scheduled_lifecycle_continuation_for(self, cook_id, run_id)
    }

    /// Execute a pass and settle its claim from the returned report disposition,
    /// not from attempt-local progress or the process exit code alone.
    pub fn consume_claimed_with_dispatcher(
        &self,
        claim: ClaimedCookContinuation,
        dispatcher: &CookDispatcherResolver<'_>,
        execute: impl FnOnce(&str, &str) -> Result<(i32, CookDisposition)>,
    ) -> Result<i32> {
        if claim.data_root != self.data_root() {
            return Err(Error::validation_invalid_argument(
                "cook_continuation.store",
                "claimed Cook continuation belongs to a different durable store",
                Some(claim.data_root.display().to_string()),
                None,
            ));
        }
        consume_claimed_with_dispatcher_policy(self, claim, dispatcher, execute)
    }
}

fn lock_workspace_base_capture(lock: &File, lock_path: &Path, timeout: Duration) -> Result<()> {
    use fs4::fs_std::FileExt;

    let started = Instant::now();
    let mut backoff = Duration::from_millis(1);
    loop {
        match lock.try_lock_exclusive() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some("lock Cook workspace base capture".to_string()),
                ));
            }
        }

        let waited = started.elapsed();
        if waited >= timeout {
            let mut error = Error::internal_io(
                format!(
                    "timed out after {}ms waiting for Cook workspace base capture lock at {}",
                    waited.as_millis(),
                    lock_path.display()
                ),
                Some("lock Cook workspace base capture".to_string()),
            );
            error.details = serde_json::json!({
                "kind": "workspace_base_capture_lock_timeout",
                "path": lock_path,
                "timeout_ms": timeout.as_millis(),
                "waited_ms": waited.as_millis(),
            });
            error.retryable = Some(true);
            return Err(error);
        }

        std::thread::sleep(backoff.min(timeout - waited));
        backoff = (backoff * 2).min(Duration::from_millis(50));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskCookRecipe {
    pub schema: String,
    pub cook_id: String,
    pub attempts: Vec<AgentTaskCookRecipeAttempt>,
    pub promotion_transport: Value,
    pub gate_policy: Value,
    pub retry_budget: Value,
    pub finalization: Value,
    pub source_refs: Vec<String>,
    pub runtime_generation: String,
    pub sensitive_mappings: Vec<String>,
    pub harvest_context: crate::agent_task_scheduler::HarvestExecutionContext,
    /// The admitted gate policy's Lab runner followed the attempt dispatcher
    /// instead of an explicit request, so a local fallback may clear it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defaulted_gate_runner: bool,
    /// The refused Lab preacceptance that pinned this Cook local before its
    /// managed workspace was provisioned. Replay continues locally from it
    /// without contacting Lab again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preacceptance_fallback: Option<agent_task_lifecycle::LabPreacceptanceReceipt>,
}

impl AgentTaskCookRecipe {
    /// The repository component resolved at admission, not by a follow-up plan.
    pub(crate) fn admitted_repository_component(
        &self,
    ) -> Option<agent_task_lifecycle::CookRepositoryComponent> {
        self.attempts
            .first()?
            .plan
            .metadata
            .get("cook_repository_identity")
            .and_then(agent_task_lifecycle::CookRepositoryComponent::from_admission)
    }

    /// Whether this Cook keeps gate output out of what Homeboy publishes.
    pub(crate) fn withholds_gate_output(&self) -> bool {
        self.gate_policy["withhold_gate_output"] == true
    }

    /// Who judges this Cook's green candidate on a moved target.
    fn moved_target(&self) -> crate::agent_task_gate::MovedTargetPolicy {
        serde_json::from_value(self.gate_policy["moved_target"].clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskCookRecipeAttempt {
    pub attempt: u32,
    pub run_id: String,
    pub plan: AgentTaskPlan,
    /// The immutable parent edge written atomically with this attempt.
    /// Roots have no parent. An absent edge grants no lineage authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<super::cook_lineage::CookAttemptLineage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct AgentTaskCookRecipeSupersession {
    schema: String,
    previous: AgentTaskCookRecipe,
    replacement: AgentTaskCookRecipe,
    changed_fields: Vec<String>,
}

const SUPERSESSION_SCHEMA: &str = "homeboy/agent-task-cook-recipe-supersession/v1";

/// The Cook attempt a continuation claim continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskCookContinuation {
    pub cook_id: String,
    pub run_id: String,
}

/// A continuation claim owned by exactly one lifecycle record. `claim_identity`
/// is the authority every transition is checked against, so a claim that was
/// reclaimed by another consumer can no longer complete, retry, or fail it.
#[derive(Debug)]
pub struct ClaimedCookContinuation {
    continuation: AgentTaskCookContinuation,
    lifecycle_store: agent_task_lifecycle::AgentTaskLifecycleStore,
    claim_identity: String,
    /// Durable home the claim was taken from, so a consuming store can reject a
    /// claim that belongs to a different data root.
    data_root: PathBuf,
    active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CookContinuationState {
    Absent,
    Pending,
    Claimed,
    Failed,
    Completed,
    Cancelled,
}

impl CookContinuationState {
    pub(crate) fn requires_explicit_rearm(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled)
    }
}

impl ClaimedCookContinuation {
    pub fn continuation(&self) -> &AgentTaskCookContinuation {
        &self.continuation
    }

    pub fn complete(self) -> Result<()> {
        self.transition(LifecycleContinuationTransition::Complete)
    }

    /// Return the claim to `pending`, or terminalize it once the retry budget
    /// is spent. The budget lives in the record, so a resumed consumer observes
    /// the same count the previous owner left behind.
    pub fn retry(self) -> Result<()> {
        self.transition(LifecycleContinuationTransition::Retry)
    }

    pub fn fail(self, diagnostic: &str) -> Result<()> {
        self.transition(LifecycleContinuationTransition::Fail(diagnostic))
    }

    fn transition(mut self, transition: LifecycleContinuationTransition<'_>) -> Result<()> {
        let result = transition_lifecycle_continuation(&self, transition);
        if result.is_ok() {
            self.active = false;
        }
        result
    }
}

thread_local! {
    /// Claims a continuation pass on this thread has lent to the Cook driver
    /// it runs, innermost last. An entry is `None` once the driver took it.
    static LENT_CONTINUATIONS: std::cell::RefCell<Vec<Option<ClaimedCookContinuation>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Returns a lent claim to its pass, including when the pass unwinds.
struct LentContinuation;

impl LentContinuation {
    fn lend(claim: ClaimedCookContinuation) -> Self {
        LENT_CONTINUATIONS.with(|lent| lent.borrow_mut().push(Some(claim)));
        Self
    }

    /// The claim, unless the driver took it over.
    fn take_back(self) -> Option<ClaimedCookContinuation> {
        std::mem::forget(self);
        LENT_CONTINUATIONS
            .with(|lent| lent.borrow_mut().pop())
            .flatten()
    }
}

impl Drop for LentContinuation {
    fn drop(&mut self) {
        // Dropping the returned claim settles it as an abandoned pass.
        drop(LENT_CONTINUATIONS.with(|lent| lent.borrow_mut().pop()));
    }
}

/// Complete the continuation claim the pass driving `cook_id` on this thread
/// holds, handing its ownership over to a follow-up the driver dispatches
/// itself. The published attempt owes nothing more, and the claim would
/// otherwise refuse the driver's own hand-back as a live foreign owner
/// (#19651). A Cook driven outside a continuation pass holds no claim.
pub(crate) fn hand_over_continuation_claim(cook_id: &str) -> Result<()> {
    take_lent_claim(cook_id, |_| true).map_or(Ok(()), ClaimedCookContinuation::complete)
}

/// Complete the continuation claim the pass driving `cook_id` on this thread
/// holds once the driver reached its terminal outcome, when that outcome is
/// one the pass would settle as complete anyway ([`continuation_decision`]).
/// The owner is done, so the terminal announcement reads the settled run
/// instead of a live continuation owner (#19370). A claim the outcome would
/// retry or fail stays lent; the pass settles it after the driver returns.
pub(crate) fn complete_lent_continuation_at_terminal(
    cook_id: &str,
    exit_code: i32,
    disposition: CookDisposition,
) -> Result<()> {
    let outcome = Ok((exit_code, disposition));
    take_lent_claim(cook_id, |claim| {
        claim
            .lifecycle_store
            .read_record(&claim.continuation.run_id)
            .is_ok_and(|record| {
                matches!(
                    continuation_decision(&record, &outcome),
                    ContinuationDecision::Complete
                )
            })
    })
    .map_or(Ok(()), ClaimedCookContinuation::complete)
}

/// Take the innermost claim lent on this thread for `cook_id` when `take`
/// admits it.
fn take_lent_claim(
    cook_id: &str,
    take: impl Fn(&ClaimedCookContinuation) -> bool,
) -> Option<ClaimedCookContinuation> {
    LENT_CONTINUATIONS.with(|lent| {
        let mut lent = lent.borrow_mut();
        let slot = lent.iter_mut().rev().find(|slot| {
            slot.as_ref()
                .is_some_and(|claim| claim.continuation.cook_id == cook_id)
        })?;
        slot.as_ref().is_some_and(&take).then(|| slot.take())?
    })
}

impl Drop for ClaimedCookContinuation {
    fn drop(&mut self) {
        if self.active {
            let _ = transition_lifecycle_continuation(
                self,
                LifecycleContinuationTransition::RetryWithDiagnostic(
                    "Cook continuation worker exited before recording a result; retry scheduled",
                ),
            );
            self.active = false;
        }
    }
}

pub fn persist_initial_recipe(options: &CookRequest) -> Result<AgentTaskCookRecipe> {
    CookRecipeStore::from_current_data_root()?.persist_initial_recipe(options)
}

fn persist_recipe_exclusively(
    store: &CookRecipeStore,
    recipe: &AgentTaskCookRecipe,
) -> Result<bool> {
    let path = store.recipe_path(&recipe.cook_id);
    let directory = path.parent().expect("recipe path has parent");
    fs::create_dir_all(directory)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))?;
    let json = serde_json::to_string_pretty(recipe).map_err(|error| {
        Error::internal_json(error.to_string(), Some(path.display().to_string()))
    })?;
    let staging = write_recipe_staging_file(directory, format!("{json}\n").as_bytes())?;
    let installed = match fs::hard_link(&staging, &path) {
        Ok(()) => {
            sync_directory(directory)?;
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => {
            let _ = fs::remove_file(&staging);
            return Err(Error::internal_io(
                error.to_string(),
                Some(path.display().to_string()),
            ));
        }
    };
    fs::remove_file(&staging).map_err(|error| {
        Error::internal_io(error.to_string(), Some(staging.display().to_string()))
    })?;
    if installed {
        sync_directory(directory)?;
    }
    Ok(installed)
}

fn write_recipe_staging_file(directory: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let staging = directory.join(format!(".recipe-{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staging).map_err(|error| {
        Error::internal_io(error.to_string(), Some(staging.display().to_string()))
    })?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&staging);
        return Err(Error::internal_io(
            error.to_string(),
            Some(staging.display().to_string()),
        ));
    }
    Ok(staging)
}

fn sync_directory(directory: &Path) -> Result<()> {
    File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some(directory.display().to_string()))
        })
}

/// Deterministic gates follow the cook's placement (#15668): a Lab-placed
/// cook with no explicit gate runner gates on the same runner its provider
/// attempts are dispatched to. An explicit `--gate-runner` (or a declared
/// gate command that pins its own runner) always wins, and local placement
/// is unchanged.
pub(super) fn default_gate_lab_runner_from_attempt_dispatch(
    gates: &mut crate::agent_task_gate::VerifyGateOptions,
    attempt_dispatch: &Value,
) {
    if gates.gate_environment.lab_runner.is_some()
        || attempt_dispatch.get("kind").and_then(Value::as_str) != Some("lab")
    {
        return;
    }
    let Some(runner_id) = attempt_dispatch.get("runner_id").and_then(Value::as_str) else {
        return;
    };
    for command in gates.verify.iter().chain(gates.private_verify.iter()) {
        // A declared gate that pins its own runner keeps that placement. A
        // declaration whose own runner cannot be resolved in this process
        // has not pinned one; it keeps its execution-time error surface.
        if crate::agent_task_gate::placement::declared_runner(command)
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
    }
    gates.gate_environment.lab_runner = Some(runner_id.to_string());
}

fn durable_attempt_dispatch(options: &CookRequest) -> Result<Value> {
    Ok(options
        .provider_transport
        .attempt_dispatcher
        .as_ref()
        .map(|dispatcher| dispatcher.durable_recipe())
        .transpose()?
        .unwrap_or_else(|| serde_json::json!({ "kind": "local" })))
}

/// The gate policy a fresh cook admits: its requested gates with the
/// placement-following default applied. The admitted request and its durable
/// recipe both use this policy, so a fresh cook gates exactly where a
/// continuation of the same recipe would.
pub(super) fn admitted_gate_policy(
    options: &CookRequest,
) -> Result<crate::agent_task_gate::VerifyGateOptions> {
    let mut gates = options.gates.clone();
    if gates.gate_environment.component_cwd.is_none() {
        gates.gate_environment.component_cwd = options
            .identity
            .initial_plan
            .metadata
            .pointer("/cook_repository_identity/component_cwd")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    gates.include_repro_in_candidate_gates();
    default_gate_lab_runner_from_attempt_dispatch(&mut gates, &durable_attempt_dispatch(options)?);
    gates.validate_gate_environment_placement(false)?;
    gates.select_extension_inputs()?;
    Ok(gates)
}

fn initial_recipe(options: &CookRequest) -> Result<AgentTaskCookRecipe> {
    let attempt_dispatch = durable_attempt_dispatch(options)?;
    let gates = admitted_gate_policy(options)?;
    gates.validate_extension_inputs()?;
    let defaulted_gate_runner = options.gates.gate_environment.lab_runner.is_none()
        && gates.gate_environment.lab_runner.is_some();
    let recipe = AgentTaskCookRecipe {
        schema: COOK_RECIPE_SCHEMA.to_string(),
        cook_id: options.identity.cook_id.clone(),
        attempts: vec![AgentTaskCookRecipeAttempt {
            attempt: 1,
            run_id: options.identity.initial_run_id.clone(),
            plan: options.identity.initial_plan.clone(),
            lineage: None,
        }],
        promotion_transport: serde_json::json!({
            "provider_invocation": options.provider_transport.provider_invocation,
            "attempt_dispatch": attempt_dispatch,
        }),
        gate_policy: serde_json::to_value(&gates).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize cook gate policy".to_string()),
            )
        })?,
        retry_budget: serde_json::json!({
            "max_attempts": options.retry_policy.max_attempts,
            "execution_budget": options.identity.initial_plan.options.execution_budget,
            "policy": options.identity.initial_plan.metadata["cook_retry_policy"],
            "timeouts": cook_recipe_timeout_disclosure(&options.identity.initial_plan),
        }),
        finalization: serde_json::json!({
            "no_finalize": options.finalization.no_finalize,
            "draft_pr": options.finalization.draft_pr,
            "publish_incomplete_draft": options.finalization.publish_incomplete_draft,
            "publish_mode": options.finalization.publish_mode,
            "base": options.finalization.base,
            "head": options.finalization.head,
            "title": options.finalization.title,
            "commit_message": options.finalization.commit_message,
            "protected_branches": options.finalization.protected_branches,
            "to_worktree": options.workspace.to_worktree,
            "source_worktree_path": options.workspace.source_worktree_path,
            "task_base_sha": options.workspace.task_base_sha,
        }),
        source_refs: options.workspace.source_refs.clone(),
        runtime_generation: homeboy_core::build_identity::current().display,
        sensitive_mappings: sensitive_mappings(&options.identity.initial_plan)?,
        harvest_context: options.harvest_context.clone(),
        defaulted_gate_runner,
        preacceptance_fallback: None,
    };
    Ok(recipe)
}

fn compatible_existing_recipe(
    store: &CookRecipeStore,
    recipe: &AgentTaskCookRecipe,
) -> Result<Option<AgentTaskCookRecipe>> {
    if store.recipe_exists(&recipe.cook_id) {
        let existing = store.load_recipe(&recipe.cook_id)?;
        let mut expected = recipe.clone();
        expected.attempts = existing.attempts.clone();
        expected.sensitive_mappings = existing.sensitive_mappings.clone();
        // Harvest transport belongs to the original controller execution. A
        // replay must use that persisted context rather than ambient state.
        expected.harvest_context = existing.harvest_context.clone();
        // A preacceptance fallback is a durable outcome, not a request input.
        expected
            .preacceptance_fallback
            .clone_from(&existing.preacceptance_fallback);
        // Base capture can finish between two concurrent initial admissions.
        // A request that has not captured a base yet must adopt the durable
        // recipe boundary instead of superseding the recipe another controller
        // is already continuing.
        if existing.finalization["task_base_sha"].is_string()
            && expected.finalization["task_base_sha"].is_null()
        {
            expected.finalization["task_base_sha"] = existing.finalization["task_base_sha"].clone();
        }
        let requested_attempt = recipe
            .attempts
            .first()
            .expect("validated recipe has attempt");
        let recorded_attempt = existing
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == requested_attempt.run_id);
        let inputs_match = recorded_attempt
            .map(|attempt| {
                attempt.plan == requested_attempt.plan
                    && ((existing.attempts.len() > 1 && attempt.attempt == 1)
                        || recipes_match(&existing, &expected))
            })
            .unwrap_or_else(|| {
                recipes_match(&existing, &expected)
                    && initial_attempt_inputs_match(
                        existing
                            .attempts
                            .first()
                            .expect("validated recipe has attempt"),
                        requested_attempt,
                    )
            });
        if !inputs_match {
            return Ok(None);
        }
        return Ok(Some(existing));
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RecipeFreezeBoundary {
    Provider,
    Candidate,
    Promotion,
    Gate,
    Finalization,
}

impl RecipeFreezeBoundary {
    fn name(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Candidate => "candidate",
            Self::Promotion => "promotion",
            Self::Gate => "gate",
            Self::Finalization => "finalization",
        }
    }
}

fn mismatch_freeze_boundary(field: &str) -> RecipeFreezeBoundary {
    match field {
        "promotion_transport" | "retry_budget" | "runtime_generation" | "harvest_context" => {
            RecipeFreezeBoundary::Provider
        }
        "source_refs" | "sensitive_mappings" | "attempts" => RecipeFreezeBoundary::Candidate,
        "finalization.to_worktree"
        | "finalization.source_worktree_path"
        | "finalization.task_base_sha" => RecipeFreezeBoundary::Promotion,
        "gate_policy" => RecipeFreezeBoundary::Gate,
        "finalization" => RecipeFreezeBoundary::Finalization,
        _ => RecipeFreezeBoundary::Provider,
    }
}

/// [`reached_freeze_boundary`] against an explicitly injected lifecycle root.
///
/// The freeze boundary is decided entirely by what the attempts' own records
/// say: provider executions authenticate the candidate, an applied promotion
/// locks the destination. Reading those ambiently lets another home's record of
/// the same run id decide whether this recipe is correctable (#7505).
fn reached_freeze_boundary_in_store(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
) -> Result<Option<RecipeFreezeBoundary>> {
    let mut reached = None;
    for attempt in &recipe.attempts {
        let Ok(record) = crate::agent_task_lifecycle::reconcile_status_in_store(
            lifecycle_store,
            &attempt.run_id,
            crate::agent_task_lifecycle::AgentTaskStatusOptions::default(),
            false,
        )
        .map(|outcome| outcome.record) else {
            continue;
        };
        if record.provider_executions_consumed() > 0 {
            // Provider output authenticates the source candidate. This locks
            // dispatch and candidate inputs, while destination inputs remain
            // correctable until an applied promotion exists.
            reached = Some(RecipeFreezeBoundary::Candidate);
        }
        // A payload that cannot be resolved must not make a promoted recipe
        // look unfrozen, so that error propagates.
        let promotion =
            super::recorded_promotion_report(record.cook_delivery())?.and_then(|value| {
                serde_json::from_value::<crate::agent_task_promotion::AgentTaskPromotionReport>(
                    value,
                )
                .ok()
            });
        if promotion
            .as_ref()
            .is_some_and(|promotion| promotion.status.patch_promoted())
        {
            reached = Some(RecipeFreezeBoundary::Promotion);
            if promotion.is_some_and(|promotion| {
                !promotion.gate_results.is_empty() || !promotion.deterministic_gates.is_empty()
            }) {
                reached = Some(RecipeFreezeBoundary::Gate);
            }
            if record
                .cook_delivery()
                .delivery()
                .is_some_and(|delivery| delivery.has_publication_receipt())
            {
                reached = Some(RecipeFreezeBoundary::Finalization);
            }
        }
    }
    Ok(reached)
}

/// Refuse a recipe correction once its existing attempts have crossed the
/// freeze boundary of a mismatched field.
fn ensure_correction_is_safe_in_store(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    existing: &AgentTaskCookRecipe,
    requested: &AgentTaskCookRecipe,
    mismatches: &[&str],
) -> Result<()> {
    let reached = reached_freeze_boundary_in_store(lifecycle_store, existing)?;
    let frozen = mismatches
        .iter()
        .copied()
        .filter(|field| reached.is_some_and(|boundary| mismatch_freeze_boundary(field) <= boundary))
        .collect::<Vec<_>>();
    if frozen.is_empty() {
        return Ok(());
    }
    let boundary = reached.expect("frozen fields require a reached boundary");
    Err(Error::validation_invalid_argument(
        "cook_recipe",
        format!(
            "durable cook recipe correction is unsafe after {} execution: {}. Resume the existing recipe; corrected inputs require a new Cook ID.",
            boundary.name(),
            frozen.join(", ")
        ),
        Some(requested.cook_id.clone()),
        Some(vec![format!(
            "Resume `{}` with its immutable {}-boundary inputs.",
            existing.cook_id,
            boundary.name()
        )]),
    ))
}

fn recover_pending_supersession(store: &CookRecipeStore, cook_id: &str) -> Result<()> {
    let path = store.supersession_path(cook_id);
    if !path.exists() {
        return Ok(());
    }
    let supersession: AgentTaskCookRecipeSupersession =
        serde_json::from_slice(&fs::read(&path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?)
        .map_err(|error| {
            Error::validation_invalid_argument(
                "cook_recipe",
                format!("malformed durable cook recipe supersession: {error}"),
                Some(cook_id.to_string()),
                None,
            )
        })?;
    if supersession.schema != SUPERSESSION_SCHEMA || supersession.previous.cook_id != cook_id {
        return Err(Error::validation_invalid_argument(
            "cook_recipe",
            "durable cook recipe supersession does not match its Cook",
            Some(cook_id.to_string()),
            None,
        ));
    }
    complete_supersession(store, &supersession)
}

fn write_supersession(
    store: &CookRecipeStore,
    supersession: &AgentTaskCookRecipeSupersession,
) -> Result<()> {
    let path = store.supersession_path(&supersession.previous.cook_id);
    homeboy_core::engine::local_files::write_json_file_owner_only(&path, supersession)
}

fn complete_supersession(
    store: &CookRecipeStore,
    supersession: &AgentTaskCookRecipeSupersession,
) -> Result<()> {
    // The intent is durable before either result. Replaying always replaces the
    // active recipe first, then records immutable history, so either crash point
    // converges on the same state without blocking the corrected retry.
    store.persist_recipe(&supersession.replacement)?;
    archive_recipe_revision(store, supersession)?;
    let path = store.supersession_path(&supersession.previous.cook_id);
    fs::remove_file(&path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))
}

fn archive_recipe_revision(
    store: &CookRecipeStore,
    supersession: &AgentTaskCookRecipeSupersession,
) -> Result<()> {
    let root = store
        .recipe_path(&supersession.previous.cook_id)
        .parent()
        .expect("recipe path has parent")
        .join("recipe-history");
    fs::create_dir_all(&root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?;
    let revision = format!("{:04}", supersession.previous.attempts.len());
    let recipe_path = root.join(format!("{revision}.recipe.json"));
    if recipe_path.exists() {
        let archived: AgentTaskCookRecipe =
            serde_json::from_slice(&fs::read(&recipe_path).map_err(|error| {
                Error::internal_io(error.to_string(), Some(recipe_path.display().to_string()))
            })?)
            .map_err(|error| {
                Error::validation_invalid_argument(
                    "cook_recipe",
                    format!("malformed archived cook recipe: {error}"),
                    Some(supersession.previous.cook_id.clone()),
                    None,
                )
            })?;
        if archived != supersession.previous {
            return Err(Error::validation_invalid_argument(
                "cook_recipe",
                "durable recipe revision conflicts with a different immutable history entry",
                Some(supersession.previous.cook_id.clone()),
                None,
            ));
        }
    } else {
        homeboy_core::engine::local_files::write_json_file_owner_only(
            &recipe_path,
            &supersession.previous,
        )?;
    }
    homeboy_core::engine::local_files::write_json_file_owner_only(
        &root.join(format!("{revision}.supersession.json")),
        &serde_json::json!({
            "schema": SUPERSESSION_SCHEMA,
            "cook_id": supersession.previous.cook_id,
            "replaced_attempt_run_id": supersession.previous.attempts.last().map(|attempt| &attempt.run_id),
            "replacement_attempt_run_id": supersession.replacement.attempts.last().map(|attempt| &attempt.run_id),
            "changed_fields": supersession.changed_fields,
        }),
    )?;
    Ok(())
}

/// `homeboy_plan` is a derived execution projection rebuilt by each controller
/// compile. Compare its typed source inputs, not transient projection details,
/// when deciding whether a persisted recipe may resume.
fn recipes_match(left: &AgentTaskCookRecipe, right: &AgentTaskCookRecipe) -> bool {
    recipe_mismatch_fields(left, right).is_empty()
}

fn recipe_mismatch_fields(
    left: &AgentTaskCookRecipe,
    right: &AgentTaskCookRecipe,
) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if left.schema != right.schema {
        fields.push("schema");
    }
    if left.cook_id != right.cook_id {
        fields.push("cook_id");
    }
    if left.promotion_transport != right.promotion_transport {
        fields.push("promotion_transport");
    }
    if left.gate_policy != right.gate_policy
        || left.defaulted_gate_runner != right.defaulted_gate_runner
    {
        fields.push("gate_policy");
    }
    if !retry_budgets_match(&left.retry_budget, &right.retry_budget) {
        fields.push("retry_budget");
    }
    let normalize_finalization = |value: &Value| {
        let mut value = value.clone();
        if let Some(object) = value.as_object_mut() {
            object
                .entry("publish_incomplete_draft")
                .or_insert(Value::Bool(false));
        }
        value
    };
    if normalize_finalization(&left.finalization) != normalize_finalization(&right.finalization) {
        for field in ["to_worktree", "source_worktree_path", "task_base_sha"] {
            if left.finalization.get(field) != right.finalization.get(field) {
                fields.push(match field {
                    "to_worktree" => "finalization.to_worktree",
                    "source_worktree_path" => "finalization.source_worktree_path",
                    "task_base_sha" => "finalization.task_base_sha",
                    _ => unreachable!(),
                });
            }
        }
        if [
            "no_finalize",
            "base",
            "head",
            "title",
            "commit_message",
            "protected_branches",
            "ai_tool",
            "ai_model",
        ]
        .iter()
        .any(|field| left.finalization.get(field) != right.finalization.get(field))
        {
            fields.push("finalization");
        }
    }
    if left.source_refs != right.source_refs {
        fields.push("source_refs");
    }
    if left.runtime_generation != right.runtime_generation {
        fields.push("runtime_generation");
    }
    if left.sensitive_mappings != right.sensitive_mappings {
        fields.push("sensitive_mappings");
    }
    if left.harvest_context != right.harvest_context {
        fields.push("harvest_context");
    }
    if left.attempts.len() != right.attempts.len()
        || !left
            .attempts
            .iter()
            .zip(&right.attempts)
            .all(|(left, right)| attempt_inputs_match(left, right))
    {
        fields.push("attempts");
    }
    fields
}

/// Retry-policy provenance may gain these descriptive views as the controller
/// learns to explain a resolved budget more completely. Every other policy
/// field remains immutable, including future policy-bearing fields.
fn retry_budgets_match(left: &Value, right: &Value) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    for budget in [&mut left, &mut right] {
        if let Some(policy) = budget.get_mut("policy").and_then(Value::as_object_mut) {
            for field in ["requested", "effective", "truncated", "timeouts"] {
                policy.remove(field);
            }
        }
        if let Some(budget) = budget.as_object_mut() {
            budget.remove("timeouts");
        }
    }
    left == right
}

fn cook_recipe_timeout_disclosure(plan: &AgentTaskPlan) -> Value {
    let limits = plan.tasks.first().map(|task| &task.limits);
    let provider_timeout_ms = crate::agent_task_timeout::effective_provider_timeout_ms(
        limits
            .and_then(|limits| limits.timeout_ms)
            .or(plan.options.timeout_ms),
        limits.and_then(|limits| limits.max_runtime_ms),
    );
    serde_json::json!({
        "provider_timeout_ms": provider_timeout_ms,
    })
}

fn attempt_inputs_match(
    left: &AgentTaskCookRecipeAttempt,
    right: &AgentTaskCookRecipeAttempt,
) -> bool {
    left == right
}

fn initial_attempt_inputs_match(
    left: &AgentTaskCookRecipeAttempt,
    right: &AgentTaskCookRecipeAttempt,
) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    // A CLI retry compiles fresh random run and plan identifiers. The persisted
    // recipe remains authoritative for those identities; user-supplied plan
    // inputs stay subject to the strict comparison below.
    left.run_id.clear();
    right.run_id.clear();
    left.plan.plan_id.clear();
    right.plan.plan_id.clear();
    left.plan.rebuild_homeboy_plan();
    right.plan.rebuild_homeboy_plan();
    attempt_inputs_match(&left, &right)
}

#[cfg(test)]
pub(crate) fn record_recipe_attempt(
    cook_id: &str,
    attempt: u32,
    run_id: &str,
    plan: &AgentTaskPlan,
) -> Result<AgentTaskCookRecipe> {
    CookRecipeStore::from_current_data_root()?.record_recipe_attempt(cook_id, attempt, run_id, plan)
}

/// The one writer of appended-attempt lineage (#15567): the edge lands in the
/// same recipe write as the attempt, and `validate_recipe` checks it.
pub(crate) fn record_recipe_attempt_with_lineage_in_store(
    store: &CookRecipeStore,
    cook_id: &str,
    attempt: u32,
    run_id: &str,
    plan: &AgentTaskPlan,
    lineage: Option<super::cook_lineage::CookAttemptLineage>,
) -> Result<AgentTaskCookRecipe> {
    let mut recipe = store.load_recipe(cook_id)?;
    let candidate = AgentTaskCookRecipeAttempt {
        attempt,
        run_id: run_id.to_string(),
        plan: plan.clone(),
        lineage,
    };
    if let Some(existing) = recipe
        .attempts
        .iter()
        .find(|existing| existing.attempt == attempt || existing.run_id == run_id)
    {
        let existing_value = serde_json::to_value(existing)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let candidate_value = serde_json::to_value(&candidate)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        if existing_value == candidate_value {
            return Ok(recipe);
        }
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "durable cook attempt identity is already bound to different inputs",
            Some(run_id.to_string()),
            None,
        ));
    }
    let next_attempt = recipe
        .attempts
        .iter()
        .map(|attempt| attempt.attempt)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    if attempt != next_attempt {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "durable cook attempts must be appended in order",
            Some(run_id.to_string()),
            None,
        ));
    }
    recipe.attempts.push(candidate);
    recipe.sensitive_mappings = recipe
        .attempts
        .iter()
        .map(|attempt| sensitive_mappings(&attempt.plan))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    recipe.sensitive_mappings.sort();
    recipe.sensitive_mappings.dedup();
    validate_recipe(&recipe)?;
    store.persist_recipe(&recipe)?;
    stamp_attempt_owner(store, cook_id, run_id)?;
    Ok(recipe)
}

/// The Cook that declares attempt `run_id` owns it. A record that already
/// exists carries that owner now; one created later gets it from
/// `record_cook_attempt`.
fn stamp_attempt_owner(store: &CookRecipeStore, cook_id: &str, run_id: &str) -> Result<()> {
    let lifecycle = store.lifecycle_store();
    if !lifecycle.record_exists(run_id)? {
        return Ok(());
    }
    lifecycle.advance_cook_owner(run_id, cook_id)
}

fn record_recipe_attempt_replacement_in_store_with_plan(
    store: &CookRecipeStore,
    cook_id: &str,
    replaced_run_id: &str,
    replacement_run_id: &str,
    replacement_plan: &AgentTaskPlan,
) -> Result<AgentTaskCookRecipe> {
    let mut recipe = store.load_recipe(cook_id)?;
    if let Some(existing) = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == replacement_run_id)
    {
        if recipe
            .attempts
            .iter()
            .any(|attempt| attempt.run_id == replaced_run_id && attempt.attempt == existing.attempt)
            && existing.plan == *replacement_plan
            && existing.lineage
                == Some(super::cook_lineage::CookAttemptLineage::replacement(
                    replaced_run_id,
                ))
        {
            return Ok(recipe);
        }
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "replacement run id is already bound to another durable cook attempt",
            Some(replacement_run_id.to_string()),
            None,
        ));
    }
    let replaced = recipe.attempts.last().cloned().ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "durable cook recipe has no attempt to replace",
            Some(cook_id.to_string()),
            None,
        )
    })?;
    if replaced.run_id != replaced_run_id {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "only the latest durable cook attempt can receive a replacement run",
            Some(replaced_run_id.to_string()),
            None,
        ));
    }
    recipe.attempts.push(AgentTaskCookRecipeAttempt {
        attempt: replaced.attempt,
        run_id: replacement_run_id.to_string(),
        plan: replacement_plan.clone(),
        lineage: Some(super::cook_lineage::CookAttemptLineage::replacement(
            replaced_run_id,
        )),
    });
    recipe.sensitive_mappings = canonical_sensitive_mappings(&recipe.attempts)?;
    validate_recipe(&recipe)?;
    store.persist_recipe(&recipe)?;
    stamp_attempt_owner(store, cook_id, replacement_run_id)?;
    Ok(recipe)
}

pub fn load_recipe(cook_id: &str) -> Result<AgentTaskCookRecipe> {
    CookRecipeStore::from_current_data_root()?.load_recipe(cook_id)
}

/// Whether a recipe-only Cook has been abandoned: no controller drives it and
/// its recipe has been untouched for longer than the heartbeat window. Such a
/// Cook's `running` rows are reconciliation work; `recover` stays available to
/// resume it deliberately. An unreadable recipe timestamp is never abandoned.
pub fn recipe_only_cook_is_abandoned(cook_id: &str) -> Result<bool> {
    let store = CookRecipeStore::from_current_data_root()?;
    if store.cook_driver_held(cook_id)? {
        return Ok(false);
    }
    let Ok(modified) = fs::metadata(store.recipe_path(cook_id)).and_then(|meta| meta.modified())
    else {
        return Ok(false);
    };
    Ok(chrono::Utc::now()
        .signed_duration_since(chrono::DateTime::<chrono::Utc>::from(modified))
        .num_minutes()
        >= homeboy_core::observation::RUNNING_HEARTBEAT_STALE_MINUTES)
}

#[cfg(test)]
thread_local! {
    /// Recipe files this thread has read, so tests can bound lookups.
    pub(crate) static RECIPE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn load_recipe_at(path: PathBuf, cook_id: &str) -> Result<AgentTaskCookRecipe> {
    #[cfg(test)]
    RECIPE_READS.with(|reads| reads.set(reads.get() + 1));
    let raw = fs::read_to_string(&path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))?;
    let mut recipe: AgentTaskCookRecipe = serde_json::from_str(&raw).map_err(|error| {
        Error::validation_invalid_argument(
            "cook_recipe",
            format!("malformed durable cook recipe: {error}"),
            Some(cook_id.to_string()),
            None,
        )
    })?;
    normalize_sensitive_mapping_projection(&mut recipe)?;
    validate_recipe(&recipe)?;
    if recipe.cook_id != cook_id {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.cook_id",
            "durable cook recipe identity does not match its storage location",
            Some(recipe.cook_id.clone()),
            None,
        ));
    }
    Ok(recipe)
}

/// How many deterministic gates a gate contract (the recipe's `gate_policy`,
/// or the contract a promotion report recorded) declares: its visible and
/// private verify commands and its typed test plan.
pub(crate) fn declared_gate_count(gates: &Value) -> usize {
    let commands = |key: &str| gates.get(key).and_then(Value::as_array).map_or(0, Vec::len);
    commands("verify")
        + commands("private_verify")
        + usize::from(
            gates
                .get("test_execution_plan")
                .is_some_and(|plan| !plan.is_null()),
        )
}

/// What `cook_id` declared, read from its durable recipe in the recipe store
/// bound to `lifecycle_store` (#20062). `None` when that store holds no
/// readable recipe for the Cook.
pub(crate) fn cook_declaration_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> Option<agent_task_lifecycle::CookDeclaration> {
    let recipe = CookRecipeStore::for_lifecycle_store(lifecycle_store)
        .load_recipe(cook_id)
        .ok()?;
    Some(agent_task_lifecycle::CookDeclaration {
        gates: declared_gate_count(&recipe.gate_policy),
        publication_requested: recipe.finalization["no_finalize"] != true,
        ship: recipe.attempts.first()?.plan.options.ship,
    })
}

/// Check whether the requested identity has a durable scheduler recipe.
pub fn recipe_exists(cook_id: &str) -> Result<bool> {
    Ok(CookRecipeStore::from_current_data_root()?.recipe_exists(cook_id))
}

/// Locate an orphaned attempt by its exact durable run ID. This permits an
/// operator to disambiguate a cook whose retry attempts have different plans.
/// `record` is `run_id`'s lifecycle record when the caller already read it.
pub fn load_recipe_for_attempt(
    run_id: &str,
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
) -> Result<Option<AgentTaskCookRecipe>> {
    CookRecipeStore::from_current_data_root()?.load_recipe_for_attempt(run_id, record)
}

/// The run that superseded Cook attempt `run_id`, for readers that hold only
/// the run (`status`, `diagnose`). The Cook is the run's canonical mission.
pub fn superseding_attempt_of_run(run_id: &str) -> Option<String> {
    let identities =
        agent_task_lifecycle::canonical_control_plane_identities_for_run(run_id, None).ok()??;
    CookRecipeStore::from_current_data_root()
        .ok()?
        .superseding_attempt(identities.mission.as_str(), run_id)
}

/// The dependency scopes the admitted verify gates of the Cook that owns
/// attempt `run_id` operate in, inside `repository_root`. `None` when the run
/// belongs to no readable Cook recipe or its gates give no path signal, so
/// dependency hydration stays unscoped (#19774).
pub fn cook_attempt_gate_dependency_scopes(
    run_id: &str,
    repository_root: &Path,
) -> Option<Vec<homeboy_core::deps::DependencyScope>> {
    let recipe = agent_task_lifecycle::status(run_id)
        .ok()
        .and_then(|record| record.cook_id().map(str::to_string))
        .and_then(|cook_id| load_recipe(&cook_id).ok())
        .or_else(|| load_recipe_for_attempt(run_id, None).ok().flatten())?;
    serde_json::from_value::<crate::agent_task_gate::VerifyGateOptions>(recipe.gate_policy)
        .ok()?
        .dependency_scopes(repository_root)
}

/// Prove that a lifecycle record is the exact attempt frozen by a Cook recipe.
/// Recipe membership also binds newly materialized orphan attempts before their Cook stamp.
pub fn validate_recipe_attempt_record(
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<()> {
    let controller_plan = agent_task_lifecycle::load_controller_plan(run_id)?;
    validate_recipe_attempt_record_with_controller_plan(recipe, run_id, record, &controller_plan)
}

fn validate_recipe_attempt_record_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<()> {
    let controller_plan = lifecycle_store.read_controller_plan(run_id)?;
    validate_recipe_attempt_record_with_controller_plan(recipe, run_id, record, &controller_plan)
}

pub(crate) fn validate_recipe_attempt_record_with_controller_plan(
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    controller_plan: &AgentTaskPlan,
) -> Result<()> {
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                format!(
                    "immutable Cook recipe `{}` does not declare expected attempt `{run_id}`",
                    recipe.cook_id
                ),
                Some(run_id.to_string()),
                None,
            )
        })?;
    let observed_cook_id = record.cook_id();
    if record.run_id != attempt.run_id
        || observed_cook_id.is_some_and(|cook_id| cook_id != recipe.cook_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_or_attempt_id",
            format!(
                "durable lifecycle identity mismatch: expected Cook `{}` attempt {} run `{}`; observed Cook `{}` run `{}`",
                recipe.cook_id,
                attempt.attempt,
                attempt.run_id,
                observed_cook_id.unwrap_or("<missing>"),
                record.run_id,
            ),
            Some(run_id.to_string()),
            Some(vec![
                "Inspect the immutable Cook recipe and lifecycle record; do not continue or promote across Cook identities."
                    .to_string(),
            ]),
        ));
    }
    let plan_identity_matches = controller_plan.tasks.len() == attempt.plan.tasks.len()
        && attempt.plan.tasks.iter().all(|expected| {
            controller_plan
                .tasks
                .iter()
                .find(|observed| observed.task_id == expected.task_id)
                .is_some_and(|observed| {
                    observed.source_refs == expected.source_refs
                        && observed.workspace.slug == expected.workspace.slug
                        && observed.workspace.component_id == expected.workspace.component_id
                        && observed.workspace.branch == expected.workspace.branch
                        && observed.workspace.base_ref == expected.workspace.base_ref
                        && observed.workspace.task_url == expected.workspace.task_url
                        && observed.workspace.attempt == expected.workspace.attempt
                })
        });
    if !plan_identity_matches {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts.plan",
            format!(
                "durable controller plan for Cook `{}` attempt `{run_id}` does not match the immutable recipe repository, base, and candidate inputs",
                recipe.cook_id
            ),
            Some(run_id.to_string()),
            Some(vec![
                "Inspect the controller-owned recipe and run plan; do not continue across repository or base identities."
                    .to_string(),
            ]),
        ));
    }
    Ok(())
}

/// Refresh terminal runner state, harvest its aggregate/artifacts into the
/// controller store, and return only when promotion inputs are locally verified.
pub fn reconcile_recipe_attempt_for_continuation(
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
    let recipe_store = CookRecipeStore::from_current_data_root()?;
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    reconcile_recipe_attempt_for_continuation_in_stores(
        &recipe_store,
        &lifecycle_store,
        recipe,
        run_id,
    )
}

fn reconcile_recipe_attempt_for_continuation_in_stores(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
    if lifecycle_store.record_exists(run_id)? {
        let existing = lifecycle_store.read_record_bounded(run_id)?;
        validate_recipe_attempt_record_in_store(lifecycle_store, recipe, run_id, &existing)?;
        if existing
            .cook_delivery()
            .delivery()
            .is_some_and(|delivery| delivery.has_publication_receipt())
        {
            return Ok(existing);
        }
        if super::cook_promotion::persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)?
            .is_some_and(|promotion| {
                promotion.status
                    != crate::agent_task_promotion::AgentTaskPromotionStatus::VerificationPending
            })
        {
            return Ok(existing);
        }
    }
    let record = super::cook_pre_execution::recover_recipe_attempt_with_stores(
        recipe_store,
        lifecycle_store,
        run_id,
    )?
    .ok_or_else(|| {
        Error::internal_unexpected(
            "Cook recipe unexpectedly disappeared during continuation recovery",
        )
    })?;
    validate_recipe_attempt_record_in_store(lifecycle_store, recipe, run_id, &record)?;
    // Promotion has copied and verified the selected artifact into the
    // controller-owned destination. Once its gates are green, finalization no
    // longer consumes the provider aggregate's artifact transport.
    if super::cook_promotion::persisted_promotion_for_attempt_in_store(lifecycle_store, run_id)?
        .is_some()
    {
        return Ok(record);
    }
    if record.state().is_terminal() {
        if let Ok(aggregate) = lifecycle_store.read_aggregate(run_id) {
            if !agent_task_lifecycle::terminal_artifact_projection_is_verified_in_store(
                lifecycle_store,
                &record,
                &aggregate,
            )? {
                let mut recoverable = record.clone();
                agent_task_lifecycle::record_terminal_artifact_projection_in_store(
                    lifecycle_store,
                    &mut recoverable,
                    &aggregate,
                )?;
            }
        }
    }
    let record = lifecycle_store.read_record(run_id)?;
    if let Some(reason) = agent_task_lifecycle::terminal_artifact_projection_readiness_in_store(
        lifecycle_store,
        run_id,
    )? {
        let continuation = super::cook_recovery_command_with_prefix(
            &super::cook_recovery_command_prefix_for_record(&record),
            &["recover", run_id],
        );
        return Err(Error::validation_invalid_argument(
            "cook_continuation.artifact_projection",
            format!(
                "Cook `{}` attempt `{run_id}` is terminal but its controller-owned artifact projection is not ready: {reason}",
                recipe.cook_id
            ),
            Some(run_id.to_string()),
            Some(vec![format!(
                "Retry `{continuation}` after the runner artifact can be harvested."
            )]),
        )
        .with_retryable(true));
    }
    Ok(record)
}

pub fn preflight_recipe_attempt_for_continuation_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
) -> Result<(
    agent_task_lifecycle::AgentTaskRunRecord,
    Option<AgentTaskAggregate>,
)> {
    let record = lifecycle_store.read_record_bounded(run_id)?;
    validate_recipe_attempt_record_in_store(lifecycle_store, recipe, run_id, &record)?;
    if record
        .cook_delivery()
        .delivery()
        .is_some_and(|delivery| delivery.has_publication_receipt())
    {
        return Ok((record, None));
    }
    let (record, aggregate) = lifecycle_store.read_record_with_aggregate_bounded(run_id)?;
    validate_recipe_attempt_record_in_store(lifecycle_store, recipe, run_id, &record)?;
    if super::cook_promotion::persisted_promotion_from_record(run_id, &record)?.is_some() {
        return Ok((record, aggregate));
    }
    if let Some(reason) =
        agent_task_lifecycle::terminal_artifact_projection_readiness_for_observation_readonly_in_store(
            lifecycle_store,
            &record,
            aggregate.as_ref(),
        )?
    {
        let continuation = super::cook_recovery_command_with_prefix(
            &super::cook_recovery_command_prefix_for_record(&record),
            &["recover", run_id],
        );
        return Err(Error::validation_invalid_argument(
            "cook_continuation.artifact_projection",
            format!(
                "Cook `{}` attempt `{run_id}` is terminal but its controller-owned artifact projection is not ready: {reason}",
                recipe.cook_id
            ),
            Some(run_id.to_string()),
            Some(vec![format!(
                "Retry `{continuation}` after the runner artifact can be harvested."
            )]),
        )
        .with_retryable(true));
    }
    Ok((record, aggregate))
}

pub fn enqueue_terminal_continuation(cook_id: &str, run_id: &str) -> Result<bool> {
    CookRecipeStore::from_current_data_root()?.enqueue_terminal_continuation(cook_id, run_id)
}

pub(crate) const MAX_CONTINUATION_RETRIES: u32 = 3;
/// Automatic rearms of a failed continuation whose candidate already passed
/// its gates (#20960).
const MAX_VERIFIED_CONTINUATION_REARMS: u32 = 1;
const CONTINUATION_RETRY_BACKOFF_BASE_SECS: i64 = 60;
const CONTINUATION_RETRY_BACKOFF_MAX_SECS: i64 = 600;

/// Earliest time a scheduled consumer may reclaim a continuation after its
/// `retries`-th retryable failure.
///
/// Each retry bumps the continuation generation, which immediately derives a
/// new terminal-continuation work intent. Without a deadline the daemon burned
/// the whole `MAX_CONTINUATION_RETRIES` budget within about a second, so a
/// transient condition (for example a Lab artifact projection that is still
/// being harvested) left the Cook `candidate_recoverable` with a failed
/// continuation and no PR (#15831). Explicit operator claims ignore it.
fn continuation_retry_deadline(retries: u32) -> chrono::DateTime<chrono::Utc> {
    let exponent = retries.saturating_sub(1).min(8);
    let seconds = CONTINUATION_RETRY_BACKOFF_BASE_SECS
        .saturating_mul(1_i64 << exponent)
        .min(CONTINUATION_RETRY_BACKOFF_MAX_SECS);
    chrono::Utc::now() + chrono::Duration::seconds(seconds)
}

/// Time left before a scheduled consumer may reclaim this pending
/// continuation.
fn continuation_retry_wait(work: Option<&CookContinuationWork>) -> Option<Duration> {
    let CookContinuationStage::Pending {
        next_attempt_at: Some(deadline),
        ..
    } = &work?.stage
    else {
        return None;
    };
    (*deadline - chrono::Utc::now())
        .to_std()
        .ok()
        .filter(|wait| !wait.is_zero())
}

/// Outcome of a claim made by an automatic (daemon-scheduled) consumer.
pub enum ScheduledContinuationClaim {
    Claimed(Box<ClaimedCookContinuation>),
    /// The continuation is pending but a retry deadline spaces its next
    /// automatic attempt; poll again after the returned wait.
    RetryAfter(Duration),
    /// Not claimable by this consumer; inspect the durable state.
    Unavailable,
}

/// Read-only admission view for a supervisor that consumes a continuation in a
/// separate worker process. It never claims: the worker claims for itself, so
/// the durable `owner_pid` names the process actually doing the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledContinuationGate {
    /// A retry deadline spaces the next automatic attempt.
    RetryAfter(Duration),
    /// A live process already holds the claim; observe it rather than spawn.
    HeldByLiveOwner,
    /// The continuation already finished; settle without a worker.
    Settled(CookContinuationState),
    /// A worker may run: it claims (reconstructing a missing record if needed).
    Ready,
}

impl CookRecipeStore {
    pub fn scheduled_continuation_gate(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> ScheduledContinuationGate {
        let lifecycle_store = self.lifecycle_store();
        let Ok(record) = lifecycle_store.read_record(run_id) else {
            return ScheduledContinuationGate::Ready;
        };
        let work = record.cook_continuation_work();
        let foreign_driver = self
            .foreign_cook_driver(cook_id)
            .map_or(true, |driver| driver.is_some());
        match continuation_state(work) {
            state @ (CookContinuationState::Completed
            | CookContinuationState::Failed
            | CookContinuationState::Cancelled) => ScheduledContinuationGate::Settled(state),
            CookContinuationState::Absent => ScheduledContinuationGate::Ready,
            _ if !continuation_claimable(work, foreign_driver) => {
                ScheduledContinuationGate::HeldByLiveOwner
            }
            _ => continuation_retry_wait(work).map_or(
                ScheduledContinuationGate::Ready,
                ScheduledContinuationGate::RetryAfter,
            ),
        }
    }

    /// Whether a terminal-continuation submission for `generation` of this
    /// attempt is already superseded by durable continuation state, so it
    /// must be acknowledged without submitting a controller job (#18151).
    ///
    /// Every retry bumps the generation and derives its own work intent, and
    /// the attempt's continuation job consumes whichever generation is current
    /// (claims are attempt-scoped). An older generation therefore names work
    /// a newer intent already owns, and a completed continuation has nothing
    /// left to run. Submitting either one only collides with the attempt's
    /// active fence (`terminal-cook:<cook>:<run>`), which is bound to a
    /// different request body, and the stale intent is redelivered for as
    /// long as that job lives. The current generation of an unsettled
    /// continuation is never superseded: its intent is what guarantees a job
    /// once the attempt's active job ends.
    pub fn terminal_continuation_superseded(&self, run_id: &str, generation: u64) -> bool {
        let Ok(record) = self.lifecycle_store().read_record(run_id) else {
            return false;
        };
        let work = record.cook_continuation_work();
        generation < work.map_or(0, |work| work.generation)
            || matches!(
                continuation_state(work),
                CookContinuationState::Completed | CookContinuationState::Cancelled
            )
    }
}

#[derive(Clone, Copy)]
enum LifecycleContinuationTransition<'a> {
    Complete,
    Retry,
    RetryWithDiagnostic(&'a str),
    Fail(&'a str),
}

/// The claimed continuation whose recorded owner still lives. Readers use the
/// same ownership evidence as continuation admission.
pub(crate) fn live_cook_continuation(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<&CookContinuationWork> {
    record
        .cook_continuation_work()
        .filter(|work| work.live_claim())
}

pub(crate) fn abandoned_cook_continuation(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    record
        .cook_continuation_work()
        .is_some_and(CookContinuationWork::claim_abandoned)
}

/// The observable state of a stored continuation.
fn continuation_state(work: Option<&CookContinuationWork>) -> CookContinuationState {
    match work.map(|work| &work.stage) {
        None => CookContinuationState::Absent,
        Some(CookContinuationStage::Pending { .. }) => CookContinuationState::Pending,
        Some(CookContinuationStage::Claimed { .. }) => CookContinuationState::Claimed,
        Some(CookContinuationStage::Completed) => CookContinuationState::Completed,
        Some(CookContinuationStage::Cancelled { .. }) => CookContinuationState::Cancelled,
        Some(CookContinuationStage::Failed { .. }) => CookContinuationState::Failed,
    }
}

/// The one claimability rule shared by the daemon gate, the claim and the
/// state observation, so a supervisor never spawns a worker that cannot
/// claim. Pending work is claimable, and so is a claim whose owner is gone. A
/// Cook another live controller drives is not claimable: its driver owns every
/// transition and the continuation stays pending until that driver exits
/// (#15566).
fn continuation_claimable(work: Option<&CookContinuationWork>, foreign_driver: bool) -> bool {
    !foreign_driver
        && work.is_some_and(|work| match work.stage {
            CookContinuationStage::Pending { .. } => true,
            CookContinuationStage::Claimed { .. } => work.claim_abandoned(),
            _ => false,
        })
}

/// Change the stored continuation work in a
/// [`agent_task_lifecycle::AgentTaskLifecycleStore::advance_cook_continuation`]
/// decision. Returns whether `change` changed it.
fn update_continuation_work(
    continuation: &mut CookContinuation,
    change: impl FnOnce(&mut CookContinuationWork) -> bool,
) -> bool {
    continuation.work.as_mut().is_some_and(change)
}

/// A pending, unclaimed continuation whose scheduled job is no longer live.
/// Observation only: never reconcile jobs from a status/diagnose read.
/// `ledger` is the job ledger the caller opened once for its pass.
pub(crate) fn stranded_continuation_job(
    ledger: Option<&homeboy_core::api_jobs::JobLedgerReader>,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    (continuation_state(record.cook_continuation_work()) == CookContinuationState::Pending)
        .then(|| terminal_scheduler_job(ledger, record))
        .flatten()
}

/// The scheduled consumer job, when the job ledger reports it finished.
fn terminal_scheduler_job(
    ledger: Option<&homeboy_core::api_jobs::JobLedgerReader>,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    use agent_task_lifecycle::run_owner::OwnerLiveness;
    let owner =
        record.daemon_run_owner(agent_task_lifecycle::RunOwnerRole::ContinuationScheduler)?;
    (owner.ledger_liveness(ledger) == OwnerLiveness::Dead).then(|| owner.job_id.clone())
}

/// Publish pending work for a terminal attempt with no continuation yet, or
/// rearm pending work whose scheduled job finished without consuming it.
/// Rearming stranded work spends the existing retry budget; only explicit
/// operator recovery
/// ([`claim_continuation_for_recovery_and_clear_failure_in_store`]) resets it.
fn enqueue_lifecycle_continuation(
    recipe_store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> Result<bool> {
    let lifecycle_store = recipe_store.lifecycle_store();
    let recipe = recipe_store.load_recipe(cook_id)?;
    if !recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == run_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "terminal run is not declared by the durable cook recipe",
            Some(run_id.to_string()),
            None,
        ));
    }
    reconstruct_missing_attempt_record(&lifecycle_store, &recipe, run_id)?;
    let stranded_job = terminal_scheduler_job(
        lifecycle_store.job_ledger().as_ref(),
        &lifecycle_store.read_record(run_id)?,
    );
    let mut enqueued = false;
    lifecycle_store.advance_cook_continuation(run_id, |record, continuation, write| {
        let role = agent_task_lifecycle::RunOwnerRole::ContinuationScheduler;
        let previous = continuation.work.as_ref();
        // Scheduling never revives settled or claimed work; operator recovery
        // owns that. The job read above may have been replaced since, so only
        // the scheduled job that finished strands the work.
        let stranded = match continuation_state(previous) {
            CookContinuationState::Absent | CookContinuationState::Pending => {
                stranded_job.as_deref().is_some_and(|job| {
                    record
                        .daemon_run_owner(role)
                        .is_some_and(|owner| owner.job_id == job)
                })
            }
            _ => return false,
        };
        if previous.is_some() && !stranded {
            return false;
        }
        let mut work = CookContinuationWork {
            cook_id: cook_id.to_string(),
            stage: CookContinuationStage::Pending {
                next_attempt_at: None,
                diagnostic: None,
            },
            retries: previous.map_or(0, |work| work.retries),
            generation: previous.map_or(0, |work| work.generation),
            verified_rearms: previous.map_or(0, |work| work.verified_rearms),
        };
        if stranded {
            apply_continuation_decision(&mut work, ContinuationDecision::Retry);
        }
        enqueued = matches!(work.stage, CookContinuationStage::Pending { .. });
        // New or rearmed work is not yet handed to any consumer job.
        record.release_run_owner(write, role);
        *continuation = CookContinuation {
            work: Some(work),
            scheduler: None,
        };
        true
    })?;
    Ok(enqueued)
}

fn claim_lifecycle_continuation_for(
    recipe_store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> Result<Option<ClaimedCookContinuation>> {
    let lifecycle_store = recipe_store.lifecycle_store();
    let recipe = recipe_store.load_recipe(cook_id)?;
    if !recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == run_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "terminal run is not declared by the durable cook recipe",
            Some(run_id.to_string()),
            None,
        ));
    }
    claim_lifecycle_record(&lifecycle_store, &recipe_store.data_root(), cook_id, run_id)
}

/// Claim for an automatic consumer, honoring the retry deadline that spaces
/// retryable failures. Explicit operator continuation keeps using
/// [`claim_lifecycle_continuation_for`], which claims a pending entry at once.
fn claim_scheduled_lifecycle_continuation_for(
    recipe_store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> Result<ScheduledContinuationClaim> {
    let lifecycle_store = recipe_store.lifecycle_store();
    if let Ok(record) = lifecycle_store.read_record(run_id) {
        let work = record.cook_continuation_work();
        if work.is_none() && record.state().is_terminal() {
            // Validate recipe ownership through the same publication path used
            // by reconciliation before reconstructing the missing signal.
            recipe_store.enqueue_terminal_continuation(cook_id, run_id)?;
        }
        if let Some(wait) = continuation_retry_wait(work) {
            return Ok(ScheduledContinuationClaim::RetryAfter(wait));
        }
    }
    Ok(
        match claim_lifecycle_continuation_for(recipe_store, cook_id, run_id)? {
            Some(claim) => ScheduledContinuationClaim::Claimed(Box::new(claim)),
            None => ScheduledContinuationClaim::Unavailable,
        },
    )
}

/// Rebuild the authoritative lifecycle record for a Cook attempt whose record
/// is missing, using the durable recipe that already owns that attempt's plan.
///
/// Continuation state lives on the record, so a pruned record would otherwise
/// strand recoverable work. The recipe is reconstruction authority rather than
/// invention: the plan, cook identity, and attempt number all come from it, and
/// the record is stamped so status and discovery show it as reconstructed.
fn reconstruct_missing_attempt_record(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    run_id: &str,
) -> Result<bool> {
    if lifecycle_store.record_exists(run_id)? {
        return Ok(false);
    }
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "terminal run is not declared by the durable cook recipe",
                Some(run_id.to_string()),
                None,
            )
        })?;
    agent_task_lifecycle::persist_controller_plan_in_store(lifecycle_store, run_id, &attempt.plan)?;
    let record: agent_task_lifecycle::AgentTaskRunRecord =
        serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-run/v1",
            "run_id": run_id,
            "plan_id": attempt.plan.plan_id,
            // The attempt is terminal by construction: only a terminal attempt
            // publishes continuation work. Its exact outcome is unknowable from the
            // recipe, so the reconstruction declares the recoverable terminal state
            // the continuation is about to repair.
        "state": "failed",
        "submitted_at": agent_task_lifecycle::now_timestamp(),
        "plan_path": lifecycle_store.controller_plan_path(run_id).display().to_string(),
        // The execution projection must agree with `state`, or record health
        // classifies the reconstruction as a conflicting projection and drops
        // it from every observation scan.
        "lifecycle": {
            "execution": {
                "state": "failed",
                "finished_at": agent_task_lifecycle::now_timestamp(),
                "updated_at": agent_task_lifecycle::now_timestamp(),
            },
        },
            "metadata": {
                "reconstructed_from_recipe": {
                    "schema": "homeboy/agent-task-run-record-reconstruction/v1",
                    "cook_id": recipe.cook_id,
                    "attempt": attempt.attempt,
                    "reconstructed_at": agent_task_lifecycle::now_timestamp(),
                    "reason": "continuation_requires_authoritative_record",
                },
            },
        }))
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some(format!("reconstruct lifecycle record for {run_id}")),
            )
        })?;
    // Fenced at revision 0: it creates the record, and never replaces one
    // another writer published meanwhile (#15718).
    let mut record = record;
    lifecycle_store.advance_record(
        &mut record,
        agent_task_lifecycle::AgentTaskAdvance::Submit,
        |record, write| {
            record.set_cook_membership(
                write,
                Some(agent_task_lifecycle::CookMembership {
                    cook_id: recipe.cook_id.clone(),
                    attempt: Some(attempt.attempt),
                }),
            );
            Ok(())
        },
    )?;
    Ok(true)
}

fn claimed_continuation_deadline_seconds(
    store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> u64 {
    // Claiming must also work for missing recipes so their failure can be
    // settled by the consumer. Budget reads never substitute for validation.
    let budget = store.load_recipe(cook_id).ok().and_then(|recipe| {
        let plan = &recipe
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == run_id)?
            .plan;
        let gates = serde_json::from_value(recipe.gate_policy).ok()?;
        Some(super::cook_timeout::continuation_deadline_seconds(
            plan, &gates,
        ))
    });
    budget.unwrap_or(agent_task_lifecycle::DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS)
}

fn claim_lifecycle_record(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    data_root: &Path,
    cook_id: &str,
    run_id: &str,
) -> Result<Option<ClaimedCookContinuation>> {
    let recipes = CookRecipeStore::from_data_root(data_root.to_path_buf());
    let foreign_driver = recipes.foreign_cook_driver(cook_id)?.is_some();
    let deadline = claimed_continuation_deadline_seconds(&recipes, cook_id, run_id);
    let claim_identity = format!("{}-{}", std::process::id(), Uuid::new_v4());
    let mut claimed = false;
    lifecycle_store.advance_cook_continuation(run_id, |record, continuation, write| {
        claimed = update_continuation_work(continuation, |work| {
            if work.cook_id != cook_id || !continuation_claimable(Some(work), foreign_driver) {
                return false;
            }
            work.stage = CookContinuationStage::Claimed {
                claim_identity: claim_identity.clone(),
                owner_pid: std::process::id(),
                owner_boot_id: homeboy_core::process::boot_id(),
                owner_start_identity: homeboy_core::process::process_start_identity(
                    std::process::id(),
                )
                .ok()
                .flatten(),
                cancel_requested: false,
            };
            true
        });
        if claimed {
            record.set_cook_continuation_deadline_seconds(write, deadline);
        }
        claimed
    })?;
    Ok(claimed.then(|| ClaimedCookContinuation {
        continuation: AgentTaskCookContinuation {
            cook_id: cook_id.to_string(),
            run_id: run_id.to_string(),
        },
        lifecycle_store: lifecycle_store.clone(),
        claim_identity,
        data_root: data_root.to_path_buf(),
        active: true,
    }))
}

/// Materialize a settlement in the locked durable continuation. All retry
/// paths spend the same budget and advance the same generation.
fn apply_continuation_decision(work: &mut CookContinuationWork, decision: ContinuationDecision) {
    work.stage = match decision {
        ContinuationDecision::Complete => CookContinuationStage::Completed,
        ContinuationDecision::Fail(diagnostic) => CookContinuationStage::Failed { diagnostic },
        ContinuationDecision::Retry => {
            work.retries = work.retries.saturating_add(1);
            work.generation = work.generation.saturating_add(1);
            if work.retries > MAX_CONTINUATION_RETRIES {
                CookContinuationStage::Failed {
                    diagnostic: "cook continuation retry budget exhausted".to_string(),
                }
            } else {
                CookContinuationStage::Pending {
                    next_attempt_at: Some(continuation_retry_deadline(work.retries)),
                    diagnostic: None,
                }
            }
        }
    };
}

/// Settle a claimed continuation. An attempt its Cook already superseded
/// owes nothing more: any settlement completes it, so it neither spends the
/// Cook's retry budget nor terminalizes into a needs-attention alert while the
/// successor runs (#20238).
fn transition_lifecycle_continuation(
    claim: &ClaimedCookContinuation,
    transition: LifecycleContinuationTransition<'_>,
) -> Result<()> {
    let claim_identity = claim.claim_identity.as_str();
    let transition = if CookRecipeStore::from_data_root(claim.data_root.clone())
        .superseding_attempt(&claim.continuation.cook_id, &claim.continuation.run_id)
        .is_some()
    {
        LifecycleContinuationTransition::Complete
    } else {
        transition
    };
    let mut transitioned = false;
    claim.lifecycle_store.advance_cook_continuation(&claim.continuation.run_id, |_, continuation, _| {
        update_continuation_work(continuation, |work| {
            if !matches!(
                &work.stage,
                CookContinuationStage::Claimed { claim_identity: held, .. } if held == claim_identity
            ) {
                return false;
            }
            if work.cancel_requested() {
                work.stage = CookContinuationStage::Cancelled { stopped_worker: None };
                transitioned = true;
                return true;
            }
            match transition {
                LifecycleContinuationTransition::Complete => {
                    apply_continuation_decision(work, ContinuationDecision::Complete);
                }
                LifecycleContinuationTransition::Retry => {
                    apply_continuation_decision(work, ContinuationDecision::Retry);
                }
                LifecycleContinuationTransition::RetryWithDiagnostic(diagnostic) => {
                    apply_continuation_decision(work, ContinuationDecision::Retry);
                    // Abandoned workers are immediately claimable, unlike
                    // spaced automatic retries of a completed pass.
                    work.stage = match work.stage {
                        CookContinuationStage::Failed { .. } => CookContinuationStage::Failed {
                            diagnostic:
                                "cook continuation retry budget exhausted after an abandoned worker"
                                    .to_string(),
                        },
                        _ => CookContinuationStage::Pending {
                            next_attempt_at: None,
                            diagnostic: Some(diagnostic.to_string()),
                        },
                    };
                }
                LifecycleContinuationTransition::Fail(diagnostic) => {
                    apply_continuation_decision(
                        work,
                        ContinuationDecision::Fail(diagnostic.to_owned()),
                    );
                }
            }
            transitioned = true;
            true
        })
    })?;
    if transitioned {
        agent_task_lifecycle::run_processes::release(&claim.continuation.run_id);
        Ok(())
    } else {
        Err(Error::internal_unexpected(
            "Cook continuation claim is no longer owned by this consumer",
        ))
    }
}

/// The continuation's recorded failure diagnostic, when it is terminally
/// failed. Automatic consumers use it to announce the stop (#15831).
pub fn failed_continuation_diagnostic_in_store(
    store: &CookRecipeStore,
    run_id: &str,
) -> Result<Option<String>> {
    let record = store.lifecycle_store().read_record(run_id)?;
    Ok(
        match record.cook_continuation_work().map(|work| &work.stage) {
            Some(CookContinuationStage::Failed { diagnostic }) => Some(diagnostic.clone()),
            _ => None,
        },
    )
}

/// Continuation state for one Cook attempt from its authoritative lifecycle row.
pub fn continuation_state_in_store(
    store: &CookRecipeStore,
    cook_id: &str,
    run_id: &str,
) -> Result<CookContinuationState> {
    let Ok(record) = store.lifecycle_store().read_record(run_id) else {
        return Ok(CookContinuationState::Absent);
    };
    observe_continuation_state(&record, cook_id)
}

/// The single continuation reader, over the attempt's already-read record.
/// The state query, the claim preflight and Cook settlement all resolve
/// through this, so they can never disagree about the same attempt.
pub(crate) fn observe_continuation_state(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    cook_id: &str,
) -> Result<CookContinuationState> {
    let run_id = record.run_id.as_str();
    let work = record.cook_continuation_work();
    let state = continuation_state(work);
    if matches!(
        state,
        CookContinuationState::Pending | CookContinuationState::Claimed
    ) && work.map(|work| work.cook_id.as_str()) != Some(cook_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_continuation.cook_id",
            "continuation belongs to a different Cook",
            Some(run_id.to_string()),
            None,
        ));
    }
    // A claim whose owner is gone is recoverable work, not a live claim.
    if state == CookContinuationState::Claimed && continuation_claimable(work, false) {
        return Ok(CookContinuationState::Pending);
    }
    Ok(state)
}

/// Observe whether the exact lifecycle continuation claim that `agent-task recover`
/// will make is currently admissible without mutating the record.
pub fn preflight_continuation_claim(
    cook_id: &str,
    run_id: &str,
    rearm: bool,
) -> Result<CookContinuationState> {
    let store = CookRecipeStore::from_current_data_root()?;
    let lifecycle_store = store.lifecycle_store();
    if let Some(driver) = store.foreign_cook_driver(cook_id)? {
        return Err(Error::validation_invalid_argument(
            "cook_continuation.claim",
            format!(
                "Cook `{cook_id}` is being driven by another live controller (pid {}); it cannot be continued concurrently",
                if driver.trim().is_empty() { "unknown" } else { driver.trim() }
            ),
            Some(run_id.to_string()),
            Some(vec![format!(
                "Watch it with `homeboy agent-task status {cook_id}`, or retry `homeboy agent-task recover {cook_id} --preflight` after that controller exits."
            )]),
        ));
    }
    let record = lifecycle_store.read_record_bounded(run_id)?;
    if !rearm && record.has_live_execution_step_owner() {
        return Err(Error::validation_invalid_argument(
            "cook_continuation.claim",
            format!(
                "Cook `{cook_id}` attempt `{run_id}` cannot be claimed while its controller supervisor is active"
            ),
            Some(run_id.to_string()),
            Some(vec![format!(
                "Retry `homeboy agent-task recover {cook_id} --preflight` after the active controller finishes."
            )]),
        ));
    }
    let state = continuation_state_in_store(&store, cook_id, run_id)?;
    let admitted = if rearm {
        state.requires_explicit_rearm()
    } else {
        matches!(
            state,
            CookContinuationState::Pending | CookContinuationState::Absent
        )
    };
    if admitted {
        Ok(state)
    } else if rearm {
        Err(rearm_state_error(cook_id, run_id, state))
    } else {
        Err(Error::validation_invalid_argument(
            "cook_continuation.claim",
            format!(
                "Cook `{cook_id}` attempt `{run_id}` cannot be claimed because its continuation is {state:?}"
            ),
            Some(run_id.to_string()),
            None,
        ))
    }
}

/// Rearm a failed or cancelled continuation and clear any stale controller cause as one
/// recoverable operation: the claim, the reset budget and the cleared cause
/// land in one record write.
pub fn claim_continuation_for_recovery_and_clear_failure_in_store(
    store: &CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<Option<ClaimedCookContinuation>> {
    let deadline = claimed_continuation_deadline_seconds(store, cook_id, run_id);
    let claim_identity = format!("{}-{}", std::process::id(), Uuid::new_v4());
    let mut claimed = false;
    lifecycle_store.advance_cook_continuation(run_id, |record, continuation, write| {
        let rearmed = update_continuation_work(continuation, |work| {
            if !continuation_state(Some(work)).requires_explicit_rearm() || work.cook_id != cook_id
            {
                return false;
            }
            work.stage = CookContinuationStage::Claimed {
                claim_identity: claim_identity.clone(),
                owner_pid: std::process::id(),
                owner_boot_id: homeboy_core::process::boot_id(),
                owner_start_identity: homeboy_core::process::process_start_identity(
                    std::process::id(),
                )
                .ok()
                .flatten(),
                cancel_requested: false,
            };
            work.retries = 0;
            work.verified_rearms = 0;
            true
        });
        if rearmed {
            record.set_cook_continuation_deadline_seconds(write, deadline);
            if record.controller_failure().is_some() {
                record.controller_record_mut(write).failure = None;
            }
            claimed = true;
        }
        rearmed
    })?;
    Ok(claimed.then(|| ClaimedCookContinuation {
        continuation: AgentTaskCookContinuation {
            cook_id: cook_id.to_string(),
            run_id: run_id.to_string(),
        },
        lifecycle_store: lifecycle_store.clone(),
        claim_identity,
        data_root: store.data_root(),
        active: true,
    }))
}

fn rearm_state_error(cook_id: &str, run_id: &str, state: CookContinuationState) -> Error {
    Error::validation_invalid_argument(
        "cook_continuation.rearm",
        format!(
            "Cook `{cook_id}` attempt `{run_id}` cannot be rearmed because its continuation is {state:?}; only an existing failed or cancelled continuation can be rearmed"
        ),
        Some(run_id.to_string()),
        None,
    )
}

pub(super) fn reconstruct_options(recipe: &AgentTaskCookRecipe) -> Result<CookRequest> {
    reconstruct_options_with_dispatcher(recipe, None)
}

/// Reconstruct immutable Cook inputs bound to the recipe's exact attempt
/// dispatcher. A recipe recorded by any Homeboy build reconstructs: its
/// `runtime_generation` is provenance, never an admission pin. Advancing an
/// existing attempt goes through [`super::cook_attempt_request`]; this stays
/// private to the engine.
pub(super) fn reconstruct_options_with_dispatcher(
    recipe: &AgentTaskCookRecipe,
    attempt_dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
) -> Result<CookRequest> {
    reconstruct_recipe_options(recipe, attempt_dispatcher, true)
}

/// Reconstruct immutable Cook inputs without binding the recorded attempt
/// dispatcher. Adoption never dispatches provider work, and a lifecycle-validated
/// local placement transition supersedes the recorded Lab transport. Also the
/// engine's read-only accessor for recipe policy fields (promotion recovery
/// descriptors, adoption inputs); it never advances a Cook.
pub(super) fn reconstruct_options_without_dispatcher(
    recipe: &AgentTaskCookRecipe,
) -> Result<CookRequest> {
    reconstruct_recipe_options(recipe, None, false)
}

pub(crate) fn has_unambiguous_zero_execution(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    record.provider_executions().is_empty()
        && record.provider_handles().is_empty()
        // A submitted Lab staging job can still dispatch the provider, so it
        // owns execution exactly like an accepted runner job.
        && !record.has_remote_execution_owner()
        && !agent_task_lifecycle::CookRunState::accepted_lab_handoff(record)
}

/// Whether this attempt took the Cook over from the one before it: its
/// execution started or is owned, and once it ended its own continuation or
/// recorded Cook outcome answers for the Cook.
fn attempt_carries_cook(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    if record.state().is_terminal() {
        !has_unambiguous_zero_execution(record)
            && (record.cook_continuation_work().is_some()
                || record.cook_delivery().outcome().is_some())
    } else {
        !has_unambiguous_zero_execution(record) || record.has_live_execution_step_owner()
    }
}

/// The run that speaks for a Cook or attempt id: what `agent-task status
/// <id>` reports, a workflow `cook` item settles with, and `workflow status`
/// lists for that item (#19703). A Cook with a recipe follows continuation
/// authority (its latest attempt); any other id resolves to its reader target.
pub fn cook_subject_run_id(cook_or_attempt_id: &str) -> Result<String> {
    if recipe_exists(cook_or_attempt_id)? {
        return resolve_cook_continuation_run_id(cook_or_attempt_id);
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let run_id =
        agent_task_lifecycle::resolve_cook_reader_run_id_in_store(&store, cook_or_attempt_id)?;
    if !store.record_exists(&run_id)? {
        // Only a recipe can still say which run speaks for this attempt.
        return Ok(resolve_cook_continuation_run_id(&run_id).unwrap_or(run_id));
    }
    Ok(run_id)
}

/// Resolve a Cook identifier to its latest durable attempt. Candidate selection
/// is promotion authority, not continuation authority: a failed gate-feedback
/// attempt must remain the source of the next retry.
pub fn resolve_cook_continuation_run_id(cook_or_attempt_id: &str) -> Result<String> {
    resolve_cook_continuation_in_store(
        &CookRecipeStore::from_current_data_root()?,
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        cook_or_attempt_id,
        &[],
    )
    .map(|continuation| continuation.run_id)
}

/// The attempt a Cook continues from, with the lifecycle record the
/// resolution read for it, so a caller planning on that attempt does not
/// read it again (#20473). `record` is `None` when the attempt has no
/// readable lifecycle record. An attempt that never got one because its Cook
/// was cancelled first resolves to the cancelled Cook's own record.
#[derive(Debug, Clone)]
pub struct CookContinuationSubject {
    pub run_id: String,
    pub record: Option<agent_task_lifecycle::AgentTaskRunRecord>,
}

/// [`resolve_cook_continuation_run_id`] against explicitly injected durable
/// roots.
///
/// The recipe half and the Cook-index half are one resolution across two store
/// kinds, so both are parameters and the caller pairs them. An index read from
/// another home would select an attempt this recipe has never declared — which
/// is exactly the mismatch the guard below reports, only sourced from the wrong
/// installation (#7505).
///
/// `read` holds the lifecycle records the caller already read; the resolution
/// reads only the records it needs that are not among them.
pub fn resolve_cook_continuation_in_store(
    store: &CookRecipeStore,
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_or_attempt_id: &str,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
) -> Result<CookContinuationSubject> {
    // Writers declare an attempt in the recipe before publishing it in the
    // index. Read in reverse order so a concurrent admission cannot pair an
    // older recipe with an index that already points to the new attempt.
    let indexed_run_id =
        agent_task_lifecycle::cook_index_exists_in_store(lifecycle_store, cook_or_attempt_id)?
            .then(|| {
                agent_task_lifecycle::cook_index_in_store(lifecycle_store, cook_or_attempt_id)
                    .map(|index| index.latest_run_id)
            });
    let recipe = match store.load_recipe(cook_or_attempt_id) {
        // A Cook ID can also be its original attempt's run ID. In that case the
        // Cook alias remains authoritative and must select the current candidate.
        Ok(recipe) => recipe,
        Err(cook_error) => {
            let record = read_once(lifecycle_store, read, cook_or_attempt_id);
            let recipe = store
                .load_recipe_for_attempt(cook_or_attempt_id, record.as_ref())?
                .ok_or(cook_error)?;
            let run_id = cook_or_attempt_id.to_string();
            return Ok(match record {
                Some(record) => CookContinuationSubject {
                    run_id,
                    record: Some(record),
                },
                None => unrecorded_attempt_subject(lifecycle_store, &recipe, run_id),
            });
        }
    };
    let run_id = indexed_run_id.transpose()?.unwrap_or_else(|| {
        recipe
            .attempts
            .last()
            .expect("validated recipe has an attempt")
            .run_id
            .clone()
    });
    if !recipe
        .attempts
        .iter()
        .any(|attempt| attempt.run_id == run_id)
    {
        return Err(Error::validation_invalid_argument(
            "cook_id",
            "Cook index latest attempt is not declared by the durable recipe",
            Some(recipe.cook_id.clone()),
            None,
        ));
    }
    Ok(continuation_source(lifecycle_store, &recipe, run_id, read))
}

/// Run `run_id`'s lifecycle record: the caller's copy when `read` holds it,
/// otherwise one read of the store (`None` when it has no readable record).
pub(crate) fn read_once(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
    run_id: &str,
) -> Option<agent_task_lifecycle::AgentTaskRunRecord> {
    match read.iter().find(|record| record.run_id == run_id) {
        Some(record) => Some((*record).clone()),
        None => lifecycle_store.read_record(run_id).ok(),
    }
}

/// The subject for a declared attempt with no lifecycle record: the cancelled
/// Cook itself when its cancellation closed the handoff fence, otherwise the
/// attempt, which `recover` can still materialize.
fn unrecorded_attempt_subject(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    run_id: String,
) -> CookContinuationSubject {
    match agent_task_lifecycle::cancelled_detached_cook_handoff_in_store(
        lifecycle_store,
        &recipe.cook_id,
    ) {
        Some(parent) => CookContinuationSubject {
            run_id: parent.run_id.clone(),
            record: Some(parent),
        },
        None => CookContinuationSubject {
            run_id,
            record: None,
        },
    }
}

/// A latest cancelled or failed attempt without candidate, gate, or executor
/// evidence has nothing to continue. Retryable pre-provider failures remain
/// selected so they can be retried. The Cook still owns earlier
/// attempts. Continue from the newest one that holds a recoverable candidate,
/// so its promotion and feedback loop can dispatch a fresh retry.
fn continuation_source(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &AgentTaskCookRecipe,
    latest_run_id: String,
    read: &[&agent_task_lifecycle::AgentTaskRunRecord],
) -> CookContinuationSubject {
    use homeboy_lifecycle_contract::RunExecutionState;
    let Some(latest) = read_once(lifecycle_store, read, &latest_run_id) else {
        return unrecorded_attempt_subject(lifecycle_store, recipe, latest_run_id);
    };
    let keep_latest = |latest| CookContinuationSubject {
        run_id: latest_run_id.clone(),
        record: Some(latest),
    };
    if agent_task_lifecycle::CookRunState::is_live_attempt_in_store(lifecycle_store, &latest)
        || agent_task_lifecycle::disconnected_runner_recovery_available(&latest)
    {
        return keep_latest(latest);
    }
    let empty_terminal_attempt =
        matches!(
            latest.state(),
            RunExecutionState::Cancelled
                | RunExecutionState::Failed
                | RunExecutionState::CandidateRecoverable
        ) && !agent_task_lifecycle::attempt_preserves_candidate_or_gate(
            lifecycle_store,
            &latest_run_id,
        ) && !super::cook_pre_execution::retryable_pre_execution_failure(&latest);
    // Pending feedback can replace a zero-execution failure even when its
    // original error wasn't marked retryable. Keep the replacement source,
    // rather than falling back to the earlier attempt that published the PR.
    if !empty_terminal_attempt
        || (super::cook_pre_execution::can_replace_pre_execution_attempt(&latest)
            && crate::agent_task_feedback::has_pending(lifecycle_store, &recipe.cook_id))
    {
        return keep_latest(latest);
    }
    recipe
        .attempts
        .iter()
        .rev()
        .filter(|attempt| attempt.run_id != latest_run_id)
        .find_map(|attempt| {
            read_once(lifecycle_store, read, &attempt.run_id)
                .filter(|record| {
                    let state = agent_task_lifecycle::CookRunState::of(record);
                    state.recoverable
                        || state.phase == agent_task_lifecycle::CookRunPhase::Succeeded
                })
                .map(|record| CookContinuationSubject {
                    run_id: attempt.run_id.clone(),
                    record: Some(record),
                })
        })
        .unwrap_or_else(|| keep_latest(latest))
}

fn reconstruct_recipe_options(
    recipe: &AgentTaskCookRecipe,
    attempt_dispatcher: Option<Arc<dyn AgentTaskCookAttemptDispatcher>>,
    require_attempt_dispatcher: bool,
) -> Result<CookRequest> {
    validate_recipe(recipe)?;
    let initial = recipe
        .attempts
        .first()
        .expect("validated recipe has attempt");
    let mut gates: crate::agent_task_gate::VerifyGateOptions =
        serde_json::from_value(recipe.gate_policy.clone()).map_err(|error| {
            Error::validation_invalid_argument(
                "cook_recipe.gate_policy",
                format!("malformed gate policy: {error}"),
                None,
                None,
            )
        })?;
    if gates.gate_environment.admitted_component_id.is_none() {
        gates.gate_environment.admitted_component_id =
            super::cook::cook_repository_identity_component_id(&initial.plan);
    }
    if gates.gate_environment.component_cwd.is_none() {
        gates.gate_environment.component_cwd = initial
            .plan
            .metadata
            .pointer("/cook_repository_identity/component_cwd")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    // Existing cooks pick up placement-following gates on continuation: a
    // recipe persisted before the default existed reconstructs with its
    // recorded Lab attempt runner (#15668).
    default_gate_lab_runner_from_attempt_dispatch(
        &mut gates,
        &recipe.promotion_transport["attempt_dispatch"],
    );
    let provider_invocation = recipe
        .promotion_transport
        .get("provider_invocation")
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value::<CommandInvocation>)
        .transpose()
        .map_err(|error| {
            Error::validation_invalid_argument(
                "cook_recipe.promotion_transport",
                format!("malformed provider invocation: {error}"),
                None,
                None,
            )
        })?;
    let field = |name: &str| {
        recipe.finalization.get(name).cloned().ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.finalization",
                format!("missing finalization field `{name}`"),
                None,
                None,
            )
        })
    };
    let dispatch_kind = recipe
        .promotion_transport
        .pointer("/attempt_dispatch/kind")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.promotion_transport.attempt_dispatch",
                "durable cook recipe is missing its attempt dispatcher kind",
                Some(recipe.cook_id.clone()),
                None,
            )
        })?;
    if require_attempt_dispatcher && dispatch_kind == "local" && attempt_dispatcher.is_some() {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.promotion_transport.attempt_dispatch",
            "local cook recipe cannot be reconstructed with an external dispatcher",
            Some(recipe.cook_id.clone()),
            None,
        ));
    }
    if require_attempt_dispatcher && dispatch_kind != "local" && attempt_dispatcher.is_none() {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.promotion_transport.attempt_dispatch",
            format!("cook recipe requires `{dispatch_kind}` attempt dispatcher reconstruction"),
            Some(recipe.cook_id.clone()),
            None,
        ));
    }
    Ok(CookRequest {
        identity: CookIdentity {
            cook_id: recipe.cook_id.clone(),
            initial_run_id: initial.run_id.clone(),
            initial_plan: initial.plan.clone(),
        },
        workspace: CookWorkspace {
            to_worktree: serde_json::from_value(field("to_worktree")?)
                .map_err(recipe_value_error("to_worktree"))?,
            source_worktree_path: serde_json::from_value(field("source_worktree_path")?)
                .map_err(recipe_value_error("source_worktree_path"))?,
            task_base_sha: serde_json::from_value::<Option<String>>(field("task_base_sha")?)
                .map_err(recipe_value_error("task_base_sha"))?
                .or_else(|| initial.plan.pinned_workspace_base_sha().map(str::to_string)),
            source_refs: recipe.source_refs.clone(),
        },
        provider_transport: CookProviderTransport {
            provider_invocation,
            attempt_dispatcher,
        },
        gates,
        retry_policy: CookRetryPolicy {
            max_attempts: recipe
                .retry_budget
                .get("max_attempts")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "cook_recipe.retry_budget",
                        "missing max_attempts",
                        None,
                        None,
                    )
                })? as u32,
        },
        finalization: CookFinalization {
            publish_incomplete_draft: recipe
                .finalization
                .get("publish_incomplete_draft")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            no_finalize: serde_json::from_value(field("no_finalize")?)
                .map_err(recipe_value_error("no_finalize"))?,
            // Recipes persisted before draft publication existed retain ready-PR behavior.
            draft_pr: recipe
                .finalization
                .get("draft_pr")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(recipe_value_error("draft_pr"))?
                .unwrap_or(false),
            publish_mode: recipe
                .finalization
                .get("publish_mode")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(recipe_value_error("publish_mode"))?
                .unwrap_or_default(),
            base: serde_json::from_value(field("base")?).map_err(recipe_value_error("base"))?,
            head: serde_json::from_value(field("head")?).map_err(recipe_value_error("head"))?,
            title: serde_json::from_value(field("title")?).map_err(recipe_value_error("title"))?,
            commit_message: serde_json::from_value(field("commit_message")?)
                .map_err(recipe_value_error("commit_message"))?,
            protected_branches: serde_json::from_value(field("protected_branches")?)
                .map_err(recipe_value_error("protected_branches"))?,
        },
        harvest_context: recipe.harvest_context.clone(),
    })
}

pub fn consume_claimed_with_dispatcher(
    claim: ClaimedCookContinuation,
    dispatcher: &CookDispatcherResolver<'_>,
    execute: impl FnOnce(&str, &str) -> Result<(i32, CookDisposition)>,
) -> Result<i32> {
    CookRecipeStore::from_current_data_root()?
        .consume_claimed_with_dispatcher(claim, dispatcher, execute)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ContinuationDecision {
    Complete,
    Retry,
    Fail(String),
}

/// Decide a pass's settlement from its result and the authoritative row,
/// regardless of who noticed the work.
fn continuation_decision(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    result: &Result<(i32, CookDisposition)>,
) -> ContinuationDecision {
    {
        match result {
            Err(error) if error.retryable == Some(true) => ContinuationDecision::Retry,
            Err(error) => ContinuationDecision::Fail(error.message.clone()),
            Ok((0, disposition)) => {
                let refusal = record
                    .controller_failure()
                    .filter(|failure| failure.promotion_pre_apply_refusal);
                if let (None, Some(refusal)) =
                    (&record.cook_delivery().artifacts().promotion, refusal)
                {
                    ContinuationDecision::Fail(refusal.message.clone())
                } else if disposition.is_terminal()
                    || record
                        .cook_delivery()
                        .delivery()
                        .is_some_and(|delivery| delivery.blocker.is_some())
                {
                    ContinuationDecision::Complete
                } else {
                    ContinuationDecision::Retry
                }
            }
            Ok((exit_code, _)) => {
                let reason = if let Some(failure) = record.controller_failure() {
                    failure.message.clone()
                } else if let Some(blocker) = record
                    .cook_delivery()
                    .delivery()
                    .and_then(|delivery| delivery.blocker)
                    .filter(|blocker| {
                        blocker.code == super::CookDeliveryBlockerCode::PublishRefused
                    })
                {
                    format!("{}: {}", blocker.code.as_str(), blocker.message)
                } else {
                    format!("Cook continuation exited unsuccessfully with status {exit_code}")
                };
                ContinuationDecision::Fail(reason)
            }
        }
    }
}

/// The only claim settlement owner. Callers supply the observed pass outcome;
/// claim fencing, retry spacing and budgets remain lifecycle-owned.
pub(super) fn settle_continuation(
    claim: ClaimedCookContinuation,
    decision: ContinuationDecision,
) -> Result<()> {
    match decision {
        ContinuationDecision::Complete => claim.complete(),
        ContinuationDecision::Retry => claim.retry(),
        ContinuationDecision::Fail(reason) => claim.fail(&reason),
    }
}

/// Settle a claimed continuation around one identity-only Cook pass. The
/// claim is validated through the same loader [`CookService::advance`] uses,
/// so a transport or recipe that cannot advance fails or retries the claim
/// before any pass starts.
fn consume_claimed_with_dispatcher_policy(
    store: &CookRecipeStore,
    claim: ClaimedCookContinuation,
    dispatcher: &CookDispatcherResolver<'_>,
    execute: impl FnOnce(&str, &str) -> Result<(i32, CookDisposition)>,
) -> Result<i32> {
    let lifecycle_store = store.lifecycle_store();
    let cook_id = claim.continuation().cook_id.clone();
    let run_id = claim.continuation().run_id.clone();
    // Validate once, then feed every pre-pass failure to the same settlement
    // owner. Recipe identity/transport failures remain permanent; request and
    // reconciliation failures retain their declared retryability. `Some`
    // settles the continuation without a pass: `true` when the task was
    // resolved outside the Cook, which then announces its terminal.
    let preparation = (|| -> std::result::Result<Option<bool>, (Error, bool)> {
        let recipe = store
            .load_recipe(&cook_id)
            .map_err(|error| (error, false))?;
        let Some(attempt) = recipe
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == run_id)
        else {
            return Err((
                Error::validation_invalid_argument(
                    "cook_continuation.run_id",
                    "claimed continuation is not declared by the durable cook recipe",
                    Some(run_id.clone()),
                    None,
                ),
                false,
            ));
        };
        // A superseded attempt runs no pass; its successor carries the Cook,
        // so it announces no terminal.
        if store.superseding_attempt(&cook_id, &run_id).is_some() {
            return Ok(Some(false));
        }
        if let Some(publication) = lifecycle_store
            .read_record(&run_id)
            .ok()
            .and_then(|record| {
                super::cook_continuation::external_candidate_publication(&recipe, attempt, &record)
            })
        {
            lifecycle_store
                .record_cook_finalization(&run_id, publication)
                .map_err(|error| (error, true))?;
            return Ok(Some(false));
        }
        // A task resolved outside the Cook settles it as superseded before
        // the pass resolves its possibly removed workspace (#20239).
        if super::cook_external_resolution::supersede_resolved_continuation(
            &lifecycle_store,
            &recipe,
            &run_id,
        )
        .map_err(|error| (error, true))?
        {
            return Ok(Some(true));
        }
        let transport = cook_attempt_transport(&recipe, &run_id, None, dispatcher)
            .map_err(|error| (error, false))?;
        cook_attempt_request(&recipe, &run_id, &transport).map_err(|error| {
            let retry = error.retryable == Some(true);
            (error, retry)
        })?;
        if agent_task_lifecycle::run_record_exists_in_store(&lifecycle_store, &run_id)
            .map_err(|error| (error, true))?
        {
            reconcile_recipe_attempt_for_continuation_in_stores(
                store,
                &lifecycle_store,
                &recipe,
                &run_id,
            )
            .map_err(|error| {
                let retry = error.retryable == Some(true);
                (error, retry)
            })?;
        }
        Ok(None)
    })();
    match preparation {
        Ok(Some(superseded)) => {
            claim.complete()?;
            if superseded {
                if let Err(error) = super::finish_cook_terminal(&lifecycle_store, &cook_id) {
                    homeboy_core::log_status!(
                        "agent-task",
                        "Cook {} terminal announcement after it was superseded failed: {}",
                        cook_id,
                        error
                    );
                }
            }
            return Ok(0);
        }
        Ok(None) => {}
        Err((error, retry)) => {
            let decision = if retry {
                ContinuationDecision::Retry
            } else {
                ContinuationDecision::Fail(error.message.clone())
            };
            settle_continuation(claim, decision)?;
            return Err(error);
        }
    }
    lifecycle_store.advance_when(
        &run_id,
        agent_task_lifecycle::AgentTaskAdvance::CookDelivery,
        |record, write| {
            let progress = record.cook_progress().is_some();
            if progress {
                record.set_cook_progress(write, None);
            }
            let settled = record.cook_delivery().outcome().is_some()
                && record.cook_delivery_mut(write).write_outcome(None);
            settled || progress
        },
    )?;
    // The pass lends its claim to the driver it runs, which may hand it over.
    let lent = LentContinuation::lend(claim);
    let execution = execute(&cook_id, &run_id);
    let Some(claim) = lent.take_back() else {
        return execution.map(|(code, _)| code);
    };
    let current = lifecycle_store.read_record(&run_id)?;
    let decision = if homeboy_core::foreground_wait::stop_requested().is_some() {
        ContinuationDecision::Fail("Cook continuation interrupted by cancellation".into())
    } else {
        continuation_decision(&current, &execution)
    };
    // Preserve the controller's structured cause for the supervising work job.
    let controller_error = execution
        .as_ref()
        .ok()
        .filter(|(code, _)| *code != 0)
        .and_then(|_| current.controller_failure())
        .map(|failure| {
            Error::new(
                homeboy_core::ErrorCode::InternalUnexpected,
                failure.message.clone(),
                failure.diagnostic.clone(),
            )
        });
    settle_continuation(claim, decision)?;
    // The driver defers its terminal announcement while this pass still owns
    // the attempt (#19370); the owner is done now, so announce it.
    if execution
        .as_ref()
        .is_ok_and(|(_, disposition)| disposition.is_terminal())
    {
        if let Err(error) = super::finish_cook_terminal(&lifecycle_store, &cook_id) {
            homeboy_core::log_status!(
                "agent-task",
                "Cook {} terminal announcement after its continuation failed: {}",
                cook_id,
                error
            );
        }
    }
    if let Some(error) = controller_error {
        return Err(error);
    }
    execution.map(|(code, _)| code)
}

fn recipe_value_error(field: &'static str) -> impl FnOnce(serde_json::Error) -> Error {
    move |error| {
        Error::validation_invalid_argument(
            "cook_recipe.finalization",
            format!("malformed finalization field `{field}`: {error}"),
            None,
            None,
        )
    }
}

fn validate_recipe(recipe: &AgentTaskCookRecipe) -> Result<()> {
    if recipe.schema != COOK_RECIPE_SCHEMA {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.schema",
            format!(
                "unsupported cook recipe schema `{}`; supported schema is `{COOK_RECIPE_SCHEMA}`",
                recipe.schema
            ),
            Some(recipe.schema.clone()),
            None,
        ));
    }
    if recipe.cook_id.is_empty()
        || recipe.attempts.is_empty()
        || recipe.runtime_generation.is_empty()
    {
        return Err(Error::validation_invalid_argument("cook_recipe", "cook recipe requires cook_id, at least one exact attempt, and pinned runtime generation", None, None));
    }
    let mut run_ids = std::collections::BTreeSet::new();
    for (index, attempt) in recipe.attempts.iter().enumerate() {
        if attempt.run_id.is_empty() || attempt.plan.tasks.is_empty() {
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "each cook attempt requires an exact run id and compiled non-empty plan",
                Some(attempt.run_id.clone()),
                None,
            ));
        }
        if !run_ids.insert(&attempt.run_id) {
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "each Cook run id has one immutable attempt binding",
                Some(attempt.run_id.clone()),
                None,
            ));
        }
        // A lineage edge points back into this recipe, at an attempt recorded
        // before this one. Anything else is a dangling or cyclic lineage.
        if let Some(lineage) = &attempt.lineage {
            let source = recipe.attempts[..index]
                .iter()
                .find(|earlier| earlier.run_id == lineage.source_run_id);
            let ordered = source.is_some_and(|source| match lineage.kind {
                super::cook_lineage::CookLineageKind::Replacement => {
                    recipe
                        .attempts
                        .get(index.wrapping_sub(1))
                        .is_some_and(|latest| latest.run_id == source.run_id)
                        && (source.attempt == attempt.attempt
                            || source.attempt.checked_add(1) == Some(attempt.attempt))
                }
                _ => source.attempt < attempt.attempt,
            });
            if !ordered {
                return Err(Error::validation_invalid_argument(
                    "cook_recipe.attempts.lineage",
                    "cook attempt lineage must name an earlier attempt of the same recipe",
                    Some(attempt.run_id.clone()),
                    None,
                ));
            }
        }
    }
    if recipe
        .sensitive_mappings
        .iter()
        .any(|mapping| mapping.trim().is_empty())
    {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.sensitive_mappings",
            "sensitive mappings must be explicit non-empty durable identifiers",
            None,
            None,
        ));
    }
    let declared = recipe
        .sensitive_mappings
        .iter()
        .collect::<std::collections::BTreeSet<_>>();
    let mut required_mappings = Vec::new();
    for attempt in &recipe.attempts {
        required_mappings.extend(sensitive_mappings(&attempt.plan)?);
    }
    let required = required_mappings
        .iter()
        .collect::<std::collections::BTreeSet<_>>();
    if declared != required {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.sensitive_mappings",
            "durable sensitive mappings do not exactly match the compiled attempt plans",
            None,
            None,
        ));
    }
    Ok(())
}

/// Re-derive a loaded recipe's sensitive mapping projection from its attempt
/// plans (#15338).
///
/// `sensitive_mappings` is not independent state: it is exactly the sorted,
/// deduplicated `executor.secret_env` names of the attempt plans, which remain
/// the authority. A recipe persisted with a stale projection (an in-place plan
/// rewrite that did not recompute it) would otherwise fail validation on every
/// load and strand its Cook, including `agent-task recover`. Explicitly empty names
/// are still rejected by validation.
fn normalize_sensitive_mapping_projection(recipe: &mut AgentTaskCookRecipe) -> Result<()> {
    if recipe
        .sensitive_mappings
        .iter()
        .any(|mapping| mapping.trim().is_empty())
    {
        return Ok(());
    }
    recipe.sensitive_mappings = canonical_sensitive_mappings(&recipe.attempts)?;
    Ok(())
}

fn sensitive_mappings(plan: &AgentTaskPlan) -> Result<Vec<String>> {
    let mappings = plan
        .tasks
        .iter()
        .flat_map(|task| task.executor.secret_env.iter().cloned())
        .collect::<Vec<_>>();
    if mappings.iter().any(|mapping| mapping.trim().is_empty()) {
        return Err(Error::validation_invalid_argument(
            "executor.secret_env",
            "cook recipes require explicit non-empty sensitive mappings",
            None,
            None,
        ));
    }
    Ok(mappings)
}

pub(crate) fn canonical_sensitive_mappings(
    attempts: &[AgentTaskCookRecipeAttempt],
) -> Result<Vec<String>> {
    let mut mappings = attempts
        .iter()
        .map(|attempt| sensitive_mappings(&attempt.plan))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    mappings.sort();
    mappings.dedup();
    Ok(mappings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task::{
        AgentTaskArtifact, AgentTaskExecutor, AgentTaskLimits, AgentTaskOutcome,
        AgentTaskOutcomeStatus, AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace,
    };
    use crate::agent_task_lifecycle::CookContinuationScheduler;
    use crate::agent_task_scheduler::{
        AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskProgressEvent,
    };
    use homeboy_control_plane_contract::ControlPlaneState;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The stored continuation work of `record`.
    fn work_of(record: &agent_task_lifecycle::AgentTaskRunRecord) -> CookContinuationWork {
        record
            .cook_continuation_work()
            .cloned()
            .expect("stored continuation work")
    }

    /// Change the stored continuation directly, as a fixture.
    fn edit_continuation(
        record: &mut agent_task_lifecycle::AgentTaskRunRecord,
        edit: impl FnOnce(&mut CookContinuation),
    ) {
        let mut continuation = record.cook_continuation().cloned().unwrap_or_default();
        edit(&mut continuation);
        record.set_cook_continuation_for_test(Some(continuation));
    }

    fn scheduled(record: &mut agent_task_lifecycle::AgentTaskRunRecord, job_id: uuid::Uuid) {
        use agent_task_lifecycle::{DaemonJobOwner, RunOwnerRole, StoredRunOwner};
        record.set_run_owner_for_test(StoredRunOwner::job(
            RunOwnerRole::ContinuationScheduler,
            DaemonJobOwner::new(job_id.to_string()),
        ));
    }

    fn assert_daemon_owner_liveness_across_commands() {
        use agent_task_lifecycle::run_owner::OwnerLiveness::{Dead, Live, Unverifiable};
        use agent_task_lifecycle::RunOwnerRole::ContinuationScheduler;
        for (label, liveness) in [("live", Live), ("dead", Dead), ("missing", Unverifiable)] {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let recipes = CookRecipeStore::new(context.path_roots());
            recipes.persist_recipe(&recipe()).unwrap();
            recipes
                .enqueue_terminal_continuation("cook", "run")
                .unwrap();
            let store = recipes.lifecycle_store();
            agent_task_lifecycle::record_cook_attempt_in_store(&store, "cook", 1, "run").unwrap();
            let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
                store.observation_db_path(),
            )
            .unwrap();
            let id = match liveness {
                Live => jobs.create_running("continuation").id,
                Dead => {
                    let job = jobs.create("continuation");
                    jobs.cancel(job.id, "worker stopped").unwrap();
                    job.id
                }
                Unverifiable => uuid::Uuid::new_v4(),
            };
            store
                .rewrite_record_for_test("run", |record| {
                    agent_task_lifecycle::set_run_state(
                        record,
                        homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                    );
                    scheduled(record, id);
                })
                .unwrap();
            let recovery = homeboy_core::test_support::with_isolated_home(|_| {
                super::super::cook_promotion::cook_failure_context_with_probe_policy(
                    &recipes,
                    &store,
                    "cook",
                    Some("run"),
                    "failed",
                    false,
                    None,
                )
                .unwrap()
            });
            assert_eq!(
                recovery.reason_code == "stranded_continuation",
                liveness == Dead,
                "{label}"
            );
            let mut rearmed = false;
            super::super::reconcile::reconcile_stranded_terminal_cooks(&store, |_| {
                rearmed = true;
                WorkIntentReceipt::scheduled(jobs.create("replacement").id.to_string())
            })
            .unwrap();
            assert_eq!(rearmed, liveness == Dead, "{label}");
            assert_eq!(
                agent_task_lifecycle::cancel_run_in_store(&store, "cook", None)
                    .unwrap()
                    .state(),
                homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                "{label}: cancelling the mission must not cancel its finished attempt"
            );
            let record = store.read_record("run").unwrap();
            assert_eq!(
                record
                    .daemon_run_owner(ContinuationScheduler)
                    .unwrap()
                    .job_id
                    == id.to_string(),
                liveness != Dead,
                "{label}"
            );
        }
    }

    #[test]
    fn continuation_decision_agrees_across_consumer_sweep_and_recovery() {
        assert_daemon_owner_liveness_across_commands();
        for (name, exit, retryable, refusal, stranded, expected) in [
            (
                "success",
                0,
                false,
                false,
                false,
                CookContinuationState::Completed,
            ),
            (
                "retryable failure",
                1,
                true,
                false,
                false,
                CookContinuationState::Pending,
            ),
            (
                "refused promotion",
                0,
                false,
                true,
                false,
                CookContinuationState::Failed,
            ),
            (
                "failed gate",
                1,
                false,
                false,
                false,
                CookContinuationState::Failed,
            ),
            (
                "stranded claim",
                0,
                false,
                false,
                true,
                CookContinuationState::Pending,
            ),
        ] {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let store = CookRecipeStore::new(context.path_roots());
            store.persist_recipe(&recipe()).unwrap();
            store.enqueue_terminal_continuation("cook", "run").unwrap();
            let lifecycle = store.lifecycle_store();
            let claim = store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .unwrap();
            if stranded {
                drop(claim);
            } else {
                let result = store.consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, _| {
                    if refusal {
                        lifecycle.rewrite_record_for_test("run", |record| {
                            record.controller_record_for_test().failure =
                                Some(agent_task_lifecycle::CookControllerFailure::new(
                                    serde_json::json!({"message": "promotion refused before apply",
                                    "details": {"promotion_pre_apply_refusal": true}}),
                                ));
                        })?;
                    }
                    if retryable {
                        let mut error = Error::internal_unexpected("temporary failure");
                        error.retryable = Some(true);
                        Err(error)
                    } else {
                        Ok((exit, CookDisposition::Terminal))
                    }
                });
                assert_eq!(result.is_err(), retryable, "{name}");
            }
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                expected,
                "{name}: consumer"
            );
            let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
                lifecycle.observation_db_path(),
            )
            .unwrap();
            let dead = jobs.create("table-continuation");
            jobs.cancel(dead.id, "worker stopped").unwrap();
            lifecycle
                .rewrite_record_for_test("run", |record| {
                    agent_task_lifecycle::set_run_state(
                        record,
                        homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                    );
                    scheduled(record, dead.id);
                })
                .unwrap();
            let generation = work_of(&lifecycle.read_record("run").unwrap()).generation;
            let mut scheduled = 0;
            super::super::reconcile::reconcile_stranded_terminal_cooks(&lifecycle, |_| {
                scheduled += 1;
                let replacement = jobs.create("table-replacement");
                WorkIntentReceipt::scheduled(replacement.id.to_string())
            })
            .unwrap();
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                expected,
                "{name}: sweep"
            );
            assert_eq!(
                scheduled,
                usize::from(expected == CookContinuationState::Pending),
                "{name}: scheduled"
            );
            assert_eq!(
                work_of(&lifecycle.read_record("run").unwrap()).generation,
                generation + u64::from(expected == CookContinuationState::Pending)
            );
            store.schedule_recovery_continuation("cook", "run").unwrap();
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                expected,
                "{name}: recovery"
            );
        }
    }

    /// A lifecycle store reached through a Cook recipe store must serialize on
    /// the same lifecycle lock as the lifecycle store that owns the records.
    /// Re-deriving it from the data root alone locks a different config root,
    /// so its record writes raced every correctly locked writer and lost with a
    /// spurious revision conflict.
    #[test]
    fn recipe_store_lifecycle_writes_share_the_record_owner_store_lock() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let roots = paths::PathRoots::from_environment().expect("isolated roots");
            let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::new(roots.clone());
            let recipe_store = CookRecipeStore::new(roots.clone());
            let derived = [
                recipe_store.lifecycle_store(),
                CookRecipeStore::for_lifecycle_store(&lifecycle_store).lifecycle_store(),
            ];
            for derived in derived {
                assert_eq!(derived.roots().config(), roots.config());
                let (held, wait_for_holder) = std::sync::mpsc::sync_channel(0);
                let hold = std::time::Duration::from_millis(300);
                let waited = std::thread::scope(|scope| {
                    let owner = &lifecycle_store;
                    scope.spawn(move || {
                        owner
                            .with_store_lock(|| {
                                held.send(()).expect("signal holder");
                                std::thread::sleep(hold);
                                Ok(())
                            })
                            .expect("hold the record owner lock");
                    });
                    wait_for_holder.recv().expect("holder took the lock");
                    let started = std::time::Instant::now();
                    derived
                        .with_store_lock(|| Ok(()))
                        .expect("derived store takes the lock");
                    started.elapsed()
                });
                assert!(
                    waited >= hold / 2,
                    "derived lifecycle store must wait for the record owner lock, waited {waited:?}"
                );
            }
        });
    }

    #[derive(Debug)]
    struct ReconstructedDispatcher;

    impl AgentTaskCookAttemptDispatcher for ReconstructedDispatcher {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({ "kind": "test" }))
        }

        fn dispatch_attempt(
            &self,
            _plan: AgentTaskPlan,
            _run_id: &str,
            _derived_cook_baseline: Option<
                &crate::agent_task_service::cook_baseline::DerivedCookBaselineCapability,
            >,
        ) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct LabLikeDispatcher;

    impl AgentTaskCookAttemptDispatcher for LabLikeDispatcher {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({
                "kind": "lab",
                "queue": "cook-lab",
            }))
        }

        fn dispatch_attempt(
            &self,
            _plan: AgentTaskPlan,
            _run_id: &str,
            _derived_cook_baseline: Option<
                &crate::agent_task_service::cook_baseline::DerivedCookBaselineCapability,
            >,
        ) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct LabRunnerDispatcher;

    impl AgentTaskCookAttemptDispatcher for LabRunnerDispatcher {
        fn durable_recipe(&self) -> Result<Value> {
            Ok(serde_json::json!({
                "kind": "lab",
                "runner_id": "lab-fixture",
            }))
        }

        fn dispatch_attempt(
            &self,
            _plan: AgentTaskPlan,
            _run_id: &str,
            _derived_cook_baseline: Option<
                &crate::agent_task_service::cook_baseline::DerivedCookBaselineCapability,
            >,
        ) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn recover_action_executes_the_planned_step() {
        use homeboy_control_plane_contract::*;
        for case in ["continue", "blocked", "resume", "candidate", "preflight"] {
            homeboy_core::test_support::with_isolated_home(|_| {
                let recipe = recipe();
                let run_id = &recipe.attempts[0].run_id;
                let resume_plan = AgentTaskPlan::new("resume", Vec::new());
                let plan = if case == "resume" {
                    &resume_plan
                } else {
                    &recipe.attempts[0].plan
                };
                let store =
                    agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
                agent_task_lifecycle::submit_plan(plan, Some(run_id)).unwrap();
                if case != "resume" {
                    CookRecipeStore::from_environment()
                        .unwrap()
                        .persist_recipe(&recipe)
                        .unwrap();
                    agent_task_lifecycle::record_cook_attempt_in_store(
                        &store,
                        &recipe.cook_id,
                        1,
                        run_id,
                    )
                    .unwrap();
                    store
                        .rewrite_record_for_test(run_id, |record| {
                            edit_continuation(record, |c| {
                                c.work = Some(CookContinuationWork {
                                    cook_id: recipe.cook_id.clone(),
                                    stage: CookContinuationStage::Claimed {
                                        claim_identity: "dead".into(),
                                        owner_pid: u32::MAX,
                                        owner_boot_id: None,
                                        owner_start_identity: None,
                                        cancel_requested: false,
                                    },
                                    retries: 0,
                                    generation: 0,
                                    verified_rearms: 0,
                                });
                            });
                        })
                        .unwrap();
                    if case == "blocked" {
                        store
                            .update_cook_index(&recipe.cook_id, |index| {
                                index.cancellation_fence =
                                    Some(serde_json::json!({"reason": "test blocker"}));
                                true
                            })
                            .unwrap()
                            .expect("cook index");
                    }
                }
                let service = crate::orchestration::OrchestrationService::new(
                    crate::orchestration::LifecycleStoreLookup::new(store.clone()),
                );
                let request = ControlPlaneActionRequest {
                    schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.into(),
                    effect_id: action_effect_id("test", run_id, "recover", case),
                    action: ControlPlaneAction::Recover,
                    idempotency_key: case.into(),
                    actor: "test".into(),
                    expected_updated_at: None,
                    confirmed: true,
                    parameters: ControlPlaneActionPayload {
                        schema: CONTROL_PLANE_RECOVER_PARAMETERS_SCHEMA.into(),
                        data: serde_json::json!({"preflight": case == "preflight", "candidate_ref": if case == "candidate" { Some("missing-candidate") } else { None }}),
                    },
                };
                let run = RunId::new(run_id).unwrap();
                if case == "blocked" {
                    let resource = crate::orchestration::project_in_store(
                        &store,
                        &store.read_record(run_id).unwrap(),
                    )
                    .unwrap();
                    let entry = resource
                        .action_eligibility
                        .unwrap()
                        .actions
                        .into_iter()
                        .find(|a| a.action == ControlPlaneAction::Recover)
                        .unwrap();
                    assert_eq!(
                        entry.availability,
                        ControlPlaneActionAvailability::Unavailable
                    );
                }
                let before = store.read_record(run_id).unwrap();
                let ack = super::super::with_recovery_step_submit_for_test(
                    |_| Ok("test-recovery-job".into()),
                    || {
                        super::super::with_scheduling_daemon_start(
                            || Ok(()),
                            || service.execute_action(&run, &request),
                        )
                    },
                )
                .unwrap();
                match case {
                    "continue" => {
                        assert_eq!(
                            ack.result.data["report"]["step"]["kind"], "continue",
                            "{ack:?}"
                        );
                        assert!(
                            ack.result.data["report"]["admission"].is_object(),
                            "{ack:?}"
                        );
                        let record = store.read_record(run_id).unwrap();
                        let projection = super::super::recovery_step_projection(&store, &record)
                            .expect("admitted step is visible before any gates run");
                        assert_eq!(projection["step"], "continue");
                        assert_eq!(projection["state"], "in_flight");
                        assert_eq!(projection["job_id"], "test-recovery-job");
                        // A regate can fail before creating gate jobs: its
                        // pre-execution diagnostic still has to be visible.
                        let job_dir =
                            homeboy_core::daemon::step_job::step_job_dir("test-recovery-job")
                                .unwrap();
                        std::fs::create_dir_all(&job_dir).unwrap();
                        // A live step's own log is its progress (#19576).
                        std::fs::write(
                            job_dir.join("step.log"),
                            "gate 1 passed\n\ngate 2 candidate replay 1 running on Lab job lab-7\n",
                        )
                        .unwrap();
                        let live = super::super::recovery_step_projection(&store, &record).unwrap();
                        assert_eq!(live["state"], "in_flight");
                        assert_eq!(
                            live["progress"]["latest"],
                            "gate 2 candidate replay 1 running on Lab job lab-7"
                        );
                        assert_eq!(
                            live["progress"]["recent_lines"],
                            serde_json::json!([
                                "gate 1 passed",
                                "gate 2 candidate replay 1 running on Lab job lab-7"
                            ])
                        );
                        std::fs::write(job_dir.join("step.log"), serde_json::json!({
                            "schema": "homeboy/command-result/v3", "success": false,
                            "exit_code": 2, "diagnostics": {
                                "code": "validation.invalid_argument",
                                "message": "target filesystem is below the configured free-space reserve"
                            }
                        }).to_string()).unwrap();
                        std::fs::write(
                            job_dir.join("exit.json"),
                            r#"{"schema":"homeboy/step-exit/v1","exit_code":2}"#,
                        )
                        .unwrap();
                        let failed =
                            super::super::recovery_step_projection(&store, &record).unwrap();
                        assert_eq!(
                            failed["state"], "failed",
                            "exit is visible before terminal delivery"
                        );
                        assert!(failed["failure"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("free-space reserve"));
                        std::fs::remove_file(job_dir.join("step.log")).unwrap();
                        std::fs::remove_file(job_dir.join("exit.json")).unwrap();
                        for (exit_code, outcome, state) in [
                            (Some(2), "exited", "failed"),
                            (Some(0), "exited", "succeeded"),
                            (None, "succeeded", "succeeded"),
                            (None, "failed", "failed"),
                        ] {
                            store
                                .rewrite_record_for_test(run_id, |record| {
                                    record.execution_step_for_test().recovery_terminal =
                                        Some(crate::agent_task_lifecycle::RecoveryStepTerminal {
                                            intent_id: projection["intent_id"]
                                                .as_str()
                                                .unwrap()
                                                .to_string(),
                                            job_id: "test-recovery-job".into(),
                                            exit_code,
                                            outcome: serde_json::from_value(serde_json::json!(
                                                outcome
                                            ))
                                            .unwrap(),
                                            error: Some(serde_json::json!({
                                                "message": "runner connection lost"
                                            })),
                                        });
                                })
                                .unwrap();
                            let projection = super::super::recovery_step_projection(
                                &store,
                                &store.read_record(run_id).unwrap(),
                            )
                            .unwrap();
                            assert_eq!(projection["state"], state);
                            if outcome == "succeeded" {
                                assert_eq!(
                                    super::super::recovery_step_exit_code(run_id).unwrap(),
                                    Some(0)
                                );
                            }
                            assert_eq!(projection["exit_code"], serde_json::json!(exit_code));
                            if state == "failed" {
                                assert_eq!(
                                    projection["failure"]["code"],
                                    "agent_task.recovery_step_failed"
                                );
                                assert!(projection["failure"]["message"]
                                    .as_str()
                                    .unwrap()
                                    .contains("runner connection lost"));
                            } else {
                                assert!(projection["failure"].is_null());
                            }
                        }
                    }
                    "preflight" => {
                        assert_eq!(ack.result.data["report"]["preflight"], true, "{ack:?}");
                        assert_eq!(
                            store.read_record(run_id).unwrap().updated_at,
                            before.updated_at
                        );
                        assert_eq!(
                            service
                                .effect_status(&run, &request.effect_id)
                                .unwrap()
                                .state,
                            ControlPlaneEffectExecutionState::NotStarted
                        );
                    }
                    "candidate" => {
                        assert_eq!(ack.outcome, ControlPlaneActionOutcome::Failed);
                        assert!(ack.message.is_some());
                    }
                    "blocked" => assert_eq!(ack.outcome, ControlPlaneActionOutcome::Failed),
                    "resume" => assert_eq!(
                        ack.result.schema, CONTROL_PLANE_RECOVER_RESULT_SCHEMA,
                        "{ack:?}"
                    ),
                    _ => unreachable!(),
                }
            });
        }
    }

    fn recipe() -> AgentTaskCookRecipe {
        let request = AgentTaskRequest {
            schema: crate::agent_task::AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "task".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: vec!["TEST_TOKEN".to_string()],
                model: None,
                config: Value::Null,
            },
            instructions: "test".to_string(),
            inputs: Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace::default(),
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: Value::Null,
            provider_readiness_routing: None,
            cook_baseline: None,
        };
        let plan = AgentTaskPlan::new("plan", vec![request]);
        AgentTaskCookRecipe {
            schema: COOK_RECIPE_SCHEMA.to_string(),
            cook_id: "cook".to_string(),
            attempts: vec![AgentTaskCookRecipeAttempt {
                lineage: None,
                attempt: 1,
                run_id: "run".to_string(),
                plan: plan.clone(),
            }],
            promotion_transport: serde_json::json!({"provider_invocation": null, "attempt_dispatch": { "kind": "local" }}),
            gate_policy: serde_json::json!({"verify": [], "private_verify": [], "private_gate_reveal": "summary_only"}),
            retry_budget: serde_json::json!({"max_attempts": 1, "execution_budget": plan.options.execution_budget}),
            finalization: serde_json::json!({"no_finalize": true, "base": "main", "head": null, "title": "title", "commit_message": "message", "protected_branches": [], "ai_tool": "test", "ai_model": null, "ai_used_for": "test", "to_worktree": "target", "source_worktree_path": null, "task_base_sha": null}),
            source_refs: vec!["issue".to_string()],
            runtime_generation: homeboy_core::build_identity::current().display,
            sensitive_mappings: vec!["TEST_TOKEN".to_string()],
            harvest_context: Default::default(),
            defaulted_gate_runner: false,
            preacceptance_fallback: None,
        }
    }

    fn promotion_value(status: &str, gate_results: Value) -> Value {
        serde_json::json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": status,
            "source": { "kind": "aggregate", "task_id": "task", "run_id": "run-2" },
            "to_worktree": "corrected-target",
            "target": { "worktree": "corrected-target" },
            "candidate": { "base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree" },
            "gate_results": gate_results,
            "operator_notification": { "status": "completed", "message": "fixture" }
        })
    }

    fn lineage_store() -> (
        homeboy_core::test_support::HermeticTestContext,
        CookRecipeStore,
        AgentTaskPlan,
    ) {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let options = reconstruct_options(&recipe()).expect("recipe options");
        store
            .persist_initial_recipe(&options)
            .expect("initial recipe");
        (context, store, options.identity.initial_plan)
    }

    #[test]
    fn a_gate_fix_attempt_is_written_with_its_provenance_lineage() {
        let (_context, store, mut plan) = lineage_store();
        plan.tasks[0].inputs = serde_json::json!({ "cook_loop": {
            "review_form_required": false,
            "artifact_provenance": {
                "source_run_id": "run",
                "source_candidate_tree_sha": "abc",
            },
        }});
        let recipe = store
            .record_recipe_attempt("cook", 2, "run-2", &plan)
            .expect("gate-fix attempt");
        let lineage = recipe.attempts[1]
            .lineage
            .clone()
            .expect("lineage recorded");
        assert_eq!(lineage.source_run_id, "run");
        assert_eq!(
            lineage.kind,
            super::super::cook_lineage::CookLineageKind::GateFix
        );
        assert_eq!(lineage.source_patch_sha256.as_deref(), Some("abc"));
    }

    /// #15567: a lifecycle retry's plan says nothing about its source, so the
    /// writer records it explicitly, in the same write as the attempt; a
    /// replacement records the attempt it replaces.
    #[test]
    fn retry_and_replacement_attempts_are_written_with_their_lineage() {
        let (_context, store, plan) = lineage_store();
        store
            .record_recipe_retry_attempt("cook", 2, "run-2", &plan, "run")
            .expect("retry attempt");
        assert_eq!(
            store.load_recipe("cook").unwrap().attempts[1].lineage,
            Some(super::super::cook_lineage::CookAttemptLineage::retry("run"))
        );
        let recipe = store
            .record_recipe_attempt_replacement("cook", "run-2", "run-2b")
            .expect("replacement");
        assert_eq!(
            recipe.attempts[2].lineage,
            Some(super::super::cook_lineage::CookAttemptLineage::replacement(
                "run-2"
            ))
        );
    }

    /// A stored attempt cannot gain a different parent authority on replay.
    #[test]
    fn replay_cannot_rebind_lineage_and_leaves_recipe_bytes_unchanged() {
        let (_context, store, plan) = lineage_store();
        store
            .record_recipe_attempt("cook", 2, "run-2", &plan)
            .unwrap();
        assert_eq!(store.load_recipe("cook").unwrap().attempts[1].lineage, None);
        let before = std::fs::read(store.recipe_path("cook")).unwrap();
        store
            .record_recipe_retry_attempt("cook", 2, "run-2", &plan, "run")
            .expect_err("lineage is part of immutable attempt identity");
        assert_eq!(std::fs::read(store.recipe_path("cook")).unwrap(), before);
    }

    #[test]
    fn lineage_must_name_an_earlier_attempt_of_the_same_recipe() {
        let mut dangling = recipe();
        let mut second = dangling.attempts[0].clone();
        second.attempt = 2;
        second.run_id = "run-2".to_string();
        second.lineage = Some(super::super::cook_lineage::CookAttemptLineage::retry(
            "elsewhere",
        ));
        dangling.attempts.push(second.clone());
        assert!(validate_recipe(&dangling)
            .unwrap_err()
            .to_string()
            .contains("must name an earlier attempt"));

        let mut forward = recipe();
        forward.attempts[0].lineage = Some(super::super::cook_lineage::CookAttemptLineage::retry(
            "run-2",
        ));
        second.lineage = None;
        forward.attempts.push(second.clone());
        assert!(
            validate_recipe(&forward).is_err(),
            "edge to a later attempt"
        );

        let mut valid = recipe();
        second.lineage = Some(super::super::cook_lineage::CookAttemptLineage::retry("run"));
        valid.attempts.push(second);
        validate_recipe(&valid).expect("edge to an earlier attempt is valid");
    }

    #[test]
    fn injected_cook_stores_isolate_recipe_mutations_in_parallel() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let right_context = homeboy_core::test_support::HermeticTestContext::new();
        let left_store = CookRecipeStore::new(left_context.path_roots());
        let right_store = CookRecipeStore::new(right_context.path_roots());

        let mutate = |store: CookRecipeStore, source_ref: &str, plan_id: &str| {
            let mut options = reconstruct_options(&recipe()).expect("recipe options");
            options.workspace.source_refs = vec![source_ref.to_string()];
            store.persist_initial_recipe(&options)?;

            let mut retry_plan = options.identity.initial_plan;
            retry_plan.plan_id = plan_id.to_string();
            store.record_recipe_attempt("cook", 2, "run-2", &retry_plan)?;
            store.record_recipe_attempt_replacement("cook", "run-2", "run-2-replacement")?;
            Ok::<_, Error>(store)
        };

        let left = std::thread::spawn(move || mutate(left_store, "left-issue", "left-plan"));
        let right = std::thread::spawn(move || mutate(right_store, "right-issue", "right-plan"));
        let left_store = left.join().expect("left thread").expect("left mutations");
        let right_store = right
            .join()
            .expect("right thread")
            .expect("right mutations");

        let left_recipe = left_store.load_recipe("cook").expect("left recipe");
        let right_recipe = right_store.load_recipe("cook").expect("right recipe");
        assert_eq!(left_recipe.source_refs, ["left-issue"]);
        assert_eq!(right_recipe.source_refs, ["right-issue"]);
        assert_eq!(left_recipe.attempts[1].run_id, "run-2");
        assert_eq!(right_recipe.attempts[1].run_id, "run-2");
        assert_eq!(left_recipe.attempts[2].run_id, "run-2-replacement");
        assert_eq!(right_recipe.attempts[2].run_id, "run-2-replacement");
        assert_eq!(left_recipe.attempts[2].plan.plan_id, "left-plan");
        assert_eq!(right_recipe.attempts[2].plan.plan_id, "right-plan");
        assert_ne!(left_store.recipe_root(), right_store.recipe_root());
    }

    /// The rooted recipe + first-attempt fixture.
    ///
    /// Submission goes through `submit_plan_with_runtime_admission` with a stub
    /// admission rather than the ambient `submit_plan`, because that entry point
    /// admits through `homeboy_core::controller_runtime`, whose FIFO admission
    /// queue and content-addressed pin store are machine-global on purpose
    /// (#7505, #12608). A test that no longer repoints HOME would otherwise
    /// enqueue against the real operator runtime store. The consequence is that
    /// the durable run created here carries `{}` for its controller-runtime pin;
    /// no caller below asserts on controller-runtime provenance.
    fn persist_recipe_run(
        store: &CookRecipeStore,
        lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> (AgentTaskCookRecipe, AgentTaskPlan) {
        let recipe = recipe();
        let plan = recipe.attempts[0].plan.clone();
        store.persist_recipe(&recipe).unwrap();
        lifecycle_store
            .submit_plan_with_runtime_admission(&plan, "run", |_| Ok(serde_json::json!({})))
            .unwrap();
        crate::agent_task_lifecycle::record_cook_attempt_in_store(
            lifecycle_store,
            "cook",
            1,
            "run",
        )
        .unwrap();
        (recipe, plan)
    }

    /// Claim the fixture's continuation and consume it through an injected
    /// normal-cook boundary.
    fn consume_next_from(
        store: &CookRecipeStore,
        execute: impl FnOnce(&str, &str) -> Result<(i32, CookDisposition)>,
    ) -> Result<Option<i32>> {
        let Some(claim) = claim_next_from(store)? else {
            return Ok(None);
        };
        store
            .consume_claimed_with_dispatcher(claim, &|_| Ok(None), execute)
            .map(Some)
    }

    /// Claim the fixture's continuation the way the daemon's scheduled consumer does.
    fn claim_next_from(store: &CookRecipeStore) -> Result<Option<ClaimedCookContinuation>> {
        Ok(
            match store.claim_scheduled_continuation_for("cook", "run")? {
                ScheduledContinuationClaim::Claimed(claim) => Some(*claim),
                _ => None,
            },
        )
    }

    /// The two durable stores one hermetic context owns, paired so a test can
    /// never mismatch a recipe root with a lifecycle root.
    fn rooted_stores(
        context: &homeboy_core::test_support::HermeticTestContext,
    ) -> (
        CookRecipeStore,
        agent_task_lifecycle::AgentTaskLifecycleStore,
    ) {
        (
            CookRecipeStore::new(context.path_roots()),
            agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots()),
        )
    }

    #[test]
    fn recipe_attempt_identity_accepts_missing_metadata_and_rejects_disagreement() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (recipe, _) = persist_recipe_run(&store, &lifecycle_store);
        let mut record =
            crate::agent_task_lifecycle::status_in_store(&lifecycle_store, "run").unwrap();
        record.set_cook_membership(&agent_task_lifecycle::SealedWrite::for_test(), None);

        // `validate_recipe_attempt_record` is exactly this call with the
        // controller plan loaded ambiently, so the plan half is rooted here too.
        validate_recipe_attempt_record_with_controller_plan(
            &recipe,
            "run",
            &record,
            &crate::agent_task_lifecycle::load_controller_plan_in_store(&lifecycle_store, "run")
                .unwrap(),
        )
        .expect("immutable recipe membership resolves unbound attempt");

        record.set_cook_id_for_test("other-cook");
        let error = validate_recipe_attempt_record_with_controller_plan(
            &recipe,
            "run",
            &record,
            &crate::agent_task_lifecycle::load_controller_plan_in_store(&lifecycle_store, "run")
                .unwrap(),
        )
        .unwrap_err();
        assert!(error
            .message
            .contains("expected Cook `cook` attempt 1 run `run`"));
        assert!(error
            .message
            .contains("observed Cook `other-cook` run `run`"));
    }

    #[test]
    fn recipe_attempt_identity_rejects_controller_plan_base_drift() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (mut recipe, _) = persist_recipe_run(&store, &lifecycle_store);
        let record = crate::agent_task_lifecycle::status_in_store(&lifecycle_store, "run").unwrap();
        recipe.attempts[0].plan.tasks[0].workspace.base_ref = Some("other-base".to_string());

        let error = validate_recipe_attempt_record_with_controller_plan(
            &recipe,
            "run",
            &record,
            &crate::agent_task_lifecycle::load_controller_plan_in_store(&lifecycle_store, "run")
                .unwrap(),
        )
        .expect_err("controller plan drift must fail closed");

        assert!(error
            .message
            .contains("does not match the immutable recipe"));
    }

    #[test]
    fn continuation_resolution_accepts_cook_and_attempt_identifiers() {
        // Before the Cook index exists the recipe alone resolves the attempt.
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        store.persist_recipe(&recipe()).unwrap();
        assert_eq!(
            resolve_cook_continuation_in_store(&store, &lifecycle_store, "cook", &[])
                .unwrap()
                .run_id,
            "run"
        );

        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        persist_recipe_run(&store, &lifecycle_store);
        for id in ["cook", "run"] {
            assert_eq!(
                resolve_cook_continuation_in_store(&store, &lifecycle_store, id, &[])
                    .unwrap()
                    .run_id,
                "run",
                "{id}"
            );
        }
    }

    /// A latest attempt that failed before any provider ran with a
    /// non-retryable failure is skipped: continuation resumes the newest
    /// attempt that holds a recoverable candidate. A retryable pre-provider
    /// failure is still selected so it can be retried.
    #[test]
    fn continuation_skips_a_stranded_pre_provider_retry_for_the_candidate_attempt() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
        lifecycle_store
            .mutate_record("run", |record| {
                record.set_state_for_test(
                    homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                );
                true
            })
            .unwrap();
        store
            .record_recipe_attempt("cook", 2, "retry", &plan)
            .unwrap();
        lifecycle_store
            .submit_plan_with_runtime_admission(&plan, "retry", |_| Ok(serde_json::json!({})))
            .unwrap();
        crate::agent_task_lifecycle::record_cook_attempt_in_store(
            &lifecycle_store,
            "cook",
            2,
            "retry",
        )
        .unwrap();
        let fail = |retryable: bool| {
            let mut record = lifecycle_store.read_record("retry").unwrap();
            record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
            record.runner_phase_for_test().pre_execution_failure = Some(serde_json::json!({
                "phase": "lab_staging_controller",
                "retryable": retryable,
            }));
            lifecycle_store.write_record(&record).unwrap();
        };

        fail(false);
        assert_eq!(
            resolve_cook_continuation_in_store(&store, &lifecycle_store, "cook", &[])
                .unwrap()
                .run_id,
            "run",
            "a stranded pre-provider retry resumes from the candidate attempt"
        );

        fail(true);
        assert_eq!(
            resolve_cook_continuation_in_store(&store, &lifecycle_store, "cook", &[])
                .unwrap()
                .run_id,
            "retry",
            "a retryable pre-provider failure is retried"
        );
    }

    #[test]
    fn continuation_and_reader_skip_empty_cancelled_or_failed_followup() {
        for state in [
            homeboy_lifecycle_contract::RunExecutionState::Cancelled,
            homeboy_lifecycle_contract::RunExecutionState::Failed,
        ] {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let (store, lifecycle_store) = rooted_stores(&context);
            let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
            lifecycle_store
                .rewrite_record_for_test("run", |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                    );
                    record.set_cook_delivery_for_test(serde_json::json!({
                        "delivery": {
                            "state": "verified",
                            "candidate": { "promotion": "applied", "target_applied": true }
                        }
                    }));
                })
                .unwrap();
            store
                .record_recipe_attempt("cook", 2, "retry", &plan)
                .unwrap();
            lifecycle_store
                .submit_plan_with_runtime_admission(&plan, "retry", |_| Ok(serde_json::json!({})))
                .unwrap();
            agent_task_lifecycle::record_cook_attempt_in_store(
                &lifecycle_store,
                "cook",
                2,
                "retry",
            )
            .unwrap();
            lifecycle_store
                .mutate_record("retry", |record| {
                    record.set_state_for_test(state);
                    true
                })
                .unwrap();
            let selected =
                resolve_cook_continuation_in_store(&store, &lifecycle_store, "cook", &[])
                    .unwrap()
                    .run_id;
            assert_eq!(selected, "run");
            assert_eq!(selected, agent_task_lifecycle::resolve_cook_reader_run_id_in_store(
                &lifecycle_store, "cook",
            ).unwrap());
        }
    }

    #[test]
    fn gate_feedback_preflight_refusal_does_not_hide_candidate() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
        lifecycle_store
            .rewrite_record_for_test("run", |record| {
                record.set_state_for_test(
                    homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
                );
                *record.candidate_for_test() = Some(crate::agent_task::AgentTaskCandidate {
                    excluded_dependency_paths: 0,
                    base_sha: "base".into(),
                    candidate_sha: "candidate".into(),
                    tree_sha: "tree".into(),
                });
            })
            .unwrap();
        let mut retry = plan;
        retry.tasks[0].metadata["cook_loop"] =
            serde_json::json!({"kind": "deterministic-gate-feedback"});
        store
            .record_recipe_attempt("cook", 2, "retry", &retry)
            .unwrap();
        lifecycle_store
            .submit_plan_with_runtime_admission(&retry, "retry", |_| Ok(serde_json::json!({})))
            .unwrap();
        lifecycle_store
            .record_cook_attempt("cook", 2, "retry")
            .unwrap();
        let mut refused = succeeded_aggregate(&retry);
        refused.totals.succeeded = 0;
        refused.totals.failed = 1;
        refused.events[0].state = ControlPlaneState::Failed;
        refused.outcomes[0].status = AgentTaskOutcomeStatus::Failed;
        refused.outcomes[0]
            .evidence_refs
            .push(crate::agent_task::AgentTaskEvidenceRef {
                kind: "scheduler".into(),
                uri: "homeboy://agent-task/committed-harvest-preflight".into(),
                label: None,
            });
        let record = lifecycle_store
            .record_run_aggregate("retry", &retry, &refused)
            .unwrap();
        assert!(record.latest_executor_evidence().is_some());
        assert_eq!(record.provider_executions_consumed(), 0);
        assert_eq!(
            resolve_cook_continuation_in_store(&store, &lifecycle_store, "cook", &[])
                .unwrap()
                .run_id,
            "run"
        );
        assert_eq!(
            agent_task_lifecycle::resolve_cook_reader_run_id_in_store(&lifecycle_store, "cook")
                .unwrap(),
            "run"
        );
        assert_eq!(
            resolve_cook_continuation_in_store(&store, &lifecycle_store, "retry", &[])
                .unwrap()
                .run_id,
            "retry"
        );
    }

    fn succeeded_aggregate(plan: &AgentTaskPlan) -> AgentTaskAggregate {
        AgentTaskAggregate {
            schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                queued: 1,
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "task".to_string(),
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("ok".to_string()),
                ..Default::default()
            }],
            events: vec![AgentTaskProgressEvent {
                task_id: "task".to_string(),
                state: ControlPlaneState::Succeeded,
                attempt: 1,
                message: Some("ok".to_string()),
            }],
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        }
    }

    #[test]
    fn recipe_schema_fails_closed_for_unknown_versions_and_missing_mappings() {
        let mut invalid = recipe();
        invalid.schema = "homeboy/agent-task-cook-recipe/v2".to_string();
        assert!(validate_recipe(&invalid)
            .unwrap_err()
            .message
            .contains("unsupported"));
        invalid.schema = COOK_RECIPE_SCHEMA.to_string();
        invalid.sensitive_mappings = vec![String::new()];
        assert!(validate_recipe(&invalid)
            .unwrap_err()
            .message
            .contains("sensitive mappings"));
    }

    /// #15338: a recipe persisted with a stale sensitive mapping projection
    /// loads with the projection re-derived from its attempt plans instead of
    /// failing validation and stranding its Cook.
    #[test]
    fn stale_sensitive_mapping_projection_is_rederived_on_load() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let mut initial = recipe();
        initial.cook_id = "stale-mappings".into();
        store.persist_recipe(&initial).expect("initial recipe");

        // Simulate the old in-place plan rewrite: the plan gains provider
        // secrets but the stored projection is not recomputed.
        let path = store.recipe_path("stale-mappings");
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["attempts"][0]["plan"]["tasks"][0]["executor"]["secret_env"] =
            serde_json::json!(["AI_PROVIDER_PI_OPENAI_ACCESS", "TEST_TOKEN"]);
        std::fs::write(&path, serde_json::to_string(&raw).unwrap()).unwrap();

        let loaded = store
            .load_recipe("stale-mappings")
            .expect("stale projection repaired");
        assert_eq!(
            loaded.sensitive_mappings,
            ["AI_PROVIDER_PI_OPENAI_ACCESS", "TEST_TOKEN"]
        );
    }

    #[test]
    fn replacing_pre_provider_attempt_recomputes_sensitive_mapping_projection() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let mut initial = recipe();
        initial.cook_id = "replacement-mappings".into();
        initial.attempts[0].run_id = "source-run".into();
        store.persist_recipe(&initial).expect("initial recipe");

        let mut replacement_plan = initial.attempts[0].plan.clone();
        replacement_plan.tasks[0].executor.secret_env = vec!["NEW_TOKEN".into()];
        let updated = record_recipe_attempt_replacement_in_store_with_plan(
            &store,
            "replacement-mappings",
            "source-run",
            "retry-run",
            &replacement_plan,
        )
        .expect("replacement mapping projection is canonical");
        assert_eq!(updated.sensitive_mappings, ["NEW_TOKEN", "TEST_TOKEN"]);
    }

    #[test]
    fn external_dispatcher_recipe_requires_and_accepts_durable_reconstruction() {
        let mut remote_recipe = recipe();
        remote_recipe.promotion_transport["attempt_dispatch"] = serde_json::json!({
            "kind": "remote"
        });

        let error = reconstruct_options(&remote_recipe).expect_err("missing dispatcher blocks");
        assert_eq!(
            error.details["field"],
            "cook_recipe.promotion_transport.attempt_dispatch"
        );
        assert_eq!(
            error.details["problem"],
            "cook recipe requires `remote` attempt dispatcher reconstruction"
        );

        let options = reconstruct_options_with_dispatcher(
            &remote_recipe,
            Some(Arc::new(ReconstructedDispatcher)),
        )
        .expect("durable dispatcher reconstruction permits normal cook gates");
        assert!(options.provider_transport.attempt_dispatcher.is_some());
    }

    /// #15668: gates follow the cook's placement. A Lab attempt dispatch
    /// gates on its runner unless an explicit `--gate-runner` was recorded;
    /// a local attempt dispatch keeps gates local.
    #[test]
    fn reconstructed_gate_placement_follows_attempt_dispatch_unless_declared() {
        for (dispatch, explicit_runner, expected) in [
            (
                serde_json::json!({ "kind": "lab", "runner_id": "lab-fixture" }),
                None,
                Some("lab-fixture"),
            ),
            (
                serde_json::json!({ "kind": "lab", "runner_id": "lab-fixture" }),
                Some("explicit-runner"),
                Some("explicit-runner"),
            ),
            (serde_json::json!({ "kind": "local" }), None, None),
        ] {
            let mut recipe = recipe();
            recipe.promotion_transport["attempt_dispatch"] = dispatch.clone();
            if let Some(runner) = explicit_runner {
                recipe.gate_policy["gate_environment"] =
                    serde_json::json!({ "lab_runner": runner });
            }

            let options =
                reconstruct_options_without_dispatcher(&recipe).expect("recipe reconstructs");
            assert_eq!(
                options.gates.gate_environment.lab_runner.as_deref(),
                expected,
                "{dispatch} explicit={explicit_runner:?}"
            );
        }
    }

    /// A declared gate command that pins its own runner keeps that placement:
    /// the attempt dispatch runner must not override it.
    #[test]
    fn declared_gate_runner_prevents_attempt_dispatch_default() {
        struct PinnedDeclarationTransport {
            previous: Arc<dyn crate::agent_task_gate::placement::LabGateTransport>,
        }

        impl crate::agent_task_gate::placement::LabGateTransport for PinnedDeclarationTransport {
            fn declared_runner(&self, command: &str) -> Result<Option<String>> {
                if command.contains("--runner declared-runner") {
                    return Ok(Some("declared-runner".to_string()));
                }
                self.previous.declared_runner(command)
            }

            fn execute(
                &self,
                cwd: &Path,
                request: &crate::agent_task_gate::placement::LabGateRequest,
                supervision: Option<&crate::agent_task_gate::GateSupervision>,
            ) -> Result<crate::agent_task_gate::placement::LabGateReceipt> {
                self.previous.execute(cwd, request, supervision)
            }
        }

        crate::agent_task_gate::placement::register_lab_gate_transport(Arc::new(
            PinnedDeclarationTransport {
                previous: crate::agent_task_gate::placement::active_transport(),
            },
        ));

        let mut pinned = recipe();
        pinned.promotion_transport["attempt_dispatch"] =
            serde_json::json!({ "kind": "lab", "runner_id": "lab-fixture" });
        pinned.gate_policy["verify"] =
            serde_json::json!(["homeboy --runner declared-runner review test --path ."]);

        let options = reconstruct_options_without_dispatcher(&pinned)
            .expect("pinned gate recipe reconstructs");
        assert_eq!(options.gates.gate_environment.lab_runner, None);
    }

    /// Cook admission persists the placement-following default into the
    /// durable gate policy of a fresh Lab cook, and the admitted request that
    /// runs the first promotion carries the same gate policy; otherwise the
    /// first attempt's gates run on the controller while only continuations
    /// gate on the runner.
    #[test]
    fn admission_persists_placement_following_gate_runner_for_lab_cooks() {
        let mut request =
            reconstruct_options_without_dispatcher(&recipe()).expect("reconstruct fixture");
        request.provider_transport.attempt_dispatcher = Some(Arc::new(LabRunnerDispatcher));

        let persisted = initial_recipe(&request).expect("admission recipe");
        assert_eq!(
            persisted.promotion_transport["attempt_dispatch"]["kind"],
            "lab"
        );
        assert_eq!(
            persisted.gate_policy["gate_environment"]["lab_runner"],
            "lab-fixture"
        );
        let admitted = admitted_gate_policy(&request).expect("admitted gate policy");
        assert_eq!(
            serde_json::to_value(&admitted).expect("serialize admitted gates"),
            persisted.gate_policy
        );

        request.provider_transport.attempt_dispatcher = Some(Arc::new(LabLikeDispatcher));
        let local_default = initial_recipe(&request).expect("admission recipe");
        assert!(local_default.gate_policy["gate_environment"]["lab_runner"].is_null());
    }

    #[test]
    fn cook_gate_extension_is_sealed_with_shared_assets_and_explicit_source_wins() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let source = homeboy_core::paths::extension("wordpress").unwrap();
            let shared = source.with_file_name("scripts");
            fs::create_dir_all(&shared).unwrap();
            fs::create_dir_all(&source).unwrap();
            fs::write(
                source.join("wordpress.json"),
                r#"{"name":"WordPress","version":"1.0.0"}"#,
            )
            .unwrap();
            fs::write(
                source.join(".homeboy-extension-root.json"),
                r#"{"shared_assets":["scripts"]}"#,
            )
            .unwrap();
            fs::write(shared.join("test-result-adapters.sh"), "helper").unwrap();

            let mut request = reconstruct_options_without_dispatcher(&recipe()).unwrap();
            request.gates.gate_environment.isolate_home = true;
            request.gates.verify =
                vec!["homeboy review test --path x --extension wordpress --skip-lint".into()];
            request.gates.private_verify =
                vec!["homeboy review test --path x --extension='wordpress'".into()];
            let persisted = initial_recipe(&request).unwrap();
            let replay = reconstruct_options_without_dispatcher(&persisted).unwrap();
            let inputs = &replay.gates.gate_environment.extension_inputs;
            assert_eq!(inputs.len(), 1);
            assert_eq!(inputs[0].source, source.to_str().unwrap());
            let seal = tempfile::tempdir().unwrap();
            let sealed = crate::agent_task_gate::placement::seal_extension_resources_with_features(
                seal.path(),
                inputs,
            )
            .unwrap();
            let packaged = Path::new(&sealed.inputs[0].source);
            assert!(packaged.join("wordpress.json").is_file());
            assert_eq!(sealed.provenance[0].shared_assets[0].path, "scripts");
            assert!(packaged
                .with_file_name("scripts")
                .join("test-result-adapters.sh")
                .is_file());

            let explicit = tempfile::tempdir().unwrap();
            request.gates.gate_environment.extension_inputs =
                vec![crate::agent_task_gate::AgentTaskGateExtensionInput {
                    id: "wordpress".into(),
                    source: explicit.path().display().to_string(),
                    identity: None,
                    sealed_manifest: None,
                }];
            let persisted = initial_recipe(&request).unwrap();
            let replay = reconstruct_options_without_dispatcher(&persisted).unwrap();
            assert_eq!(
                replay.gates.gate_environment.extension_inputs,
                request.gates.gate_environment.extension_inputs
            );

            request.gates.gate_environment.extension_inputs.clear();
            fs::remove_dir_all(source).unwrap();
            let err = initial_recipe(&request).expect_err("missing controller install");
            assert!(err
                .message
                .contains("gate extension 'wordpress' is not installed on the controller"));
        });
    }

    #[test]
    fn cook_component_cwd_survives_gate_admission_and_legacy_reconstruction() {
        let mut request =
            reconstruct_options_without_dispatcher(&recipe()).expect("reconstruct fixture");
        request.identity.initial_plan.metadata["cook_repository_identity"] =
            serde_json::json!({"component_cwd": "plugins/events"});
        let admitted = admitted_gate_policy(&request).unwrap();
        assert_eq!(
            admitted.gate_environment.component_cwd.as_deref(),
            Some("plugins/events")
        );
        let mut persisted = initial_recipe(&request).unwrap();
        assert_eq!(
            persisted.gate_policy["gate_environment"]["component_cwd"],
            "plugins/events"
        );
        // Recipes written before #18791 have the path only in the plan.
        persisted.gate_policy["gate_environment"]
            .as_object_mut()
            .unwrap()
            .remove("component_cwd");
        let restored = reconstruct_options_without_dispatcher(&persisted).unwrap();
        assert_eq!(
            restored.gates.gate_environment.component_cwd.as_deref(),
            Some("plugins/events")
        );
    }

    #[test]
    fn continuation_reconstructs_lab_dispatcher_and_grouped_request_fields() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let dispatcher: Arc<dyn AgentTaskCookAttemptDispatcher> = Arc::new(LabLikeDispatcher);
        let mut request =
            reconstruct_options_without_dispatcher(&recipe()).expect("reconstruct fixture");
        request.identity.cook_id = "lab-cook".to_string();
        request.identity.initial_run_id = "lab-run".to_string();
        request.workspace.to_worktree = "fixture@lab".to_string();
        request.workspace.source_worktree_path = Some("/tmp/lab-source".into());
        request.workspace.task_base_sha = Some("lab-base".to_string());
        request.workspace.source_refs = vec!["issue:lab".to_string()];
        request.provider_transport.provider_invocation = Some(CommandInvocation {
            argv: vec!["lab-agent".to_string()],
            ..Default::default()
        });
        request.provider_transport.attempt_dispatcher = Some(dispatcher.clone());
        request.retry_policy.max_attempts = 2;
        request.finalization.draft_pr = true;
        request.finalization.publish_mode = homeboy_core::defaults::AgentTaskPublishMode::Ready;
        request.finalization.head = Some("lab-head".to_string());

        store
            .persist_initial_recipe(&request)
            .expect("persist Lab dispatcher recipe");
        store
            .enqueue_terminal_continuation("lab-cook", "lab-run")
            .expect("enqueue persisted continuation");
        let claim = store
            .claim_continuation_for("lab-cook", "lab-run")
            .expect("claim continuation")
            .expect("persisted continuation claim");

        let resolve = move |durable_recipe: &Value| {
            assert_eq!(durable_recipe["kind"], "lab");
            assert_eq!(durable_recipe["queue"], "cook-lab");
            Ok(Some(dispatcher.clone()))
        };
        let exit_code = store
            .consume_claimed_with_dispatcher(claim, &resolve, |cook_id, run_id| {
                assert_eq!(cook_id, "lab-cook");
                assert_eq!(run_id, "lab-run");
                Ok((0, CookDisposition::InFlight))
            })
            .expect("consume Lab continuation");
        assert_eq!(exit_code, 0);

        // The pass advances through the one loader, which rebinds the
        // recorded dispatcher and every grouped request field.
        let recipe = store.load_recipe("lab-cook").unwrap();
        let transport = cook_attempt_transport(&recipe, "lab-run", None, &resolve).unwrap();
        let request = cook_attempt_request(&recipe, "lab-run", &transport).unwrap();
        assert_eq!(
            request
                .provider_transport
                .attempt_dispatcher
                .expect("injected Lab dispatcher")
                .durable_recipe()
                .unwrap(),
            serde_json::json!({ "kind": "lab", "queue": "cook-lab" })
        );
        assert_eq!(request.identity.cook_id, "lab-cook");
        assert_eq!(request.identity.initial_run_id, "lab-run");
        assert_eq!(request.workspace.to_worktree, "fixture@lab");
        assert_eq!(request.workspace.task_base_sha.as_deref(), Some("lab-base"));
        assert_eq!(request.workspace.source_refs, ["issue:lab"]);
        assert_eq!(
            request
                .provider_transport
                .provider_invocation
                .as_ref()
                .map(|invocation| invocation.argv.clone()),
            Some(vec!["lab-agent".to_string()])
        );
        assert_eq!(request.retry_policy.max_attempts, 2);
        assert!(request.finalization.draft_pr);
        // Recover replays the Cook's resolved publish mode (#20636).
        assert_eq!(
            request.finalization.publish_mode,
            homeboy_core::defaults::AgentTaskPublishMode::Ready
        );
        assert_eq!(request.finalization.head.as_deref(), Some("lab-head"));
    }

    #[test]
    fn recipe_reconstruction_reports_missing_finalization_field() {
        let mut incomplete = recipe();
        incomplete
            .finalization
            .as_object_mut()
            .expect("finalization object")
            .remove("to_worktree");

        let error = reconstruct_options(&incomplete).expect_err("missing target blocks adoption");
        assert_eq!(error.details["field"], "cook_recipe.finalization");
        assert_eq!(
            error.details["problem"],
            "missing finalization field `to_worktree`"
        );
    }

    #[test]
    fn adoption_reconstruction_hydrates_a_typed_plan_task_base() {
        let mut historical = recipe();
        historical.finalization["task_base_sha"] = Value::Null;
        historical.attempts[0].plan.cook_workspace_base =
            Some(crate::agent_task_lifecycle::CookWorkspaceBase {
                base: "main".into(),
                sha: "immutable-plan-base".into(),
                provenance: "fixture".into(),
                remote_freshness: "fixture".into(),
            });

        let adoption = reconstruct_options_without_dispatcher(&historical)
            .expect("reconstruct historical adoption");
        assert_eq!(
            adoption.workspace.task_base_sha.as_deref(),
            Some("immutable-plan-base")
        );

        historical.finalization["task_base_sha"] = serde_json::json!("recipe-base");
        let adoption = reconstruct_options_without_dispatcher(&historical)
            .expect("reconstruct current adoption");
        assert_eq!(
            adoption.workspace.task_base_sha.as_deref(),
            Some("recipe-base")
        );
    }

    #[test]
    fn terminal_continuation_keeps_the_recipe_retry_budget_for_gate_feedback() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        // A detached attempt's gate failure is remediated by this continuation
        // (#18243), so attempt 1 of 3 must leave two attempts available.
        let mut historical = recipe();
        historical.runtime_generation = "homeboy 0.291.2+96820fe8cc53".to_string();
        historical.retry_budget["max_attempts"] = serde_json::json!(3);
        store.persist_recipe(&historical).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .unwrap();

        let mut observed = None;
        let exit_code = store
            .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |cook_id, run_id| {
                observed = Some((cook_id.to_string(), run_id.to_string()));
                Ok((0, CookDisposition::Terminal))
            })
            .unwrap();

        assert_eq!(exit_code, 0);
        let (cook_id, run_id) =
            observed.expect("terminal continuation reached normal cook boundary");
        let recipe_on_disk = store.load_recipe(&cook_id).unwrap();
        let transport = cook_attempt_transport(&recipe_on_disk, &run_id, None, &|_| Ok(None))
            .expect("recorded local transport");
        let options = cook_attempt_request(&recipe_on_disk, &run_id, &transport).unwrap();
        assert_eq!(options.retry_policy.max_attempts, 3);
        assert_eq!(options.identity.initial_run_id, "run");
        assert_eq!(
            options.gates,
            serde_json::from_value(recipe().gate_policy).unwrap()
        );
        assert!(
            store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .is_none(),
            "a claimed terminal continuation cannot be consumed twice"
        );
    }

    #[test]
    fn continuation_deadline_respects_declared_budget_for_a_progressing_owner() {
        use agent_task_lifecycle::{
            cook_continuation_stall, cook_live_phase, enforce_cook_continuation_deadline_in_store,
            CookStallReason,
        };

        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle) = rooted_stores(&context);
        let mut recipe = recipe();
        recipe.attempts[0].plan.options.timeout_ms = Some(1_800_001);
        recipe.gate_policy = serde_json::json!({
            "repro": ["./repro"],
            "gate_timeout_seconds": 6_000,
        });
        store.persist_recipe(&recipe).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let _claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .unwrap();
        agent_task_lifecycle::record_promotion_progress_in_store(
            &lifecycle,
            "run",
            "gate",
            Some("./repro"),
            Some("still progressing"),
            None,
        )
        .unwrap();
        let age_pass = |elapsed| {
            lifecycle
                .advance_when(
                    "run",
                    agent_task_lifecycle::AgentTaskAdvance::PromotionProgress,
                    |record, write| {
                        let now = chrono::Utc::now();
                        let progress = record.promotion_progress_mut(write).unwrap();
                        progress.started_at =
                            Some((now - chrono::Duration::seconds(elapsed)).to_rfc3339());
                        progress.updated_at = Some(now.to_rfc3339());
                        true
                    },
                )
                .unwrap()
                .unwrap()
        };
        // One candidate gate and one base check, plus the rounded provider budget.
        let deadline = 13_801;
        let record = age_pass(11_000);
        let live = cook_live_phase(&record).unwrap();
        assert!(live.owner_live);
        assert_eq!(live.continuation_deadline_seconds, Some(deadline));
        assert!(cook_continuation_stall(&record).is_none());
        assert!(
            enforce_cook_continuation_deadline_in_store(&lifecycle, "run")
                .unwrap()
                .is_none()
        );

        let record = age_pass(deadline as i64 + 1);
        let stall = cook_continuation_stall(&record).expect("past the declared total");
        assert_eq!(stall.reason, CookStallReason::DeadlineExceeded);
        assert_eq!(stall.threshold_seconds, deadline);
        assert!(
            enforce_cook_continuation_deadline_in_store(&lifecycle, "run")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn terminal_pass_settles_the_continuation_its_driver_held_pending() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let state = || continuation_state_in_store(&store, "cook", "run").unwrap();
        // A live driver ran this attempt's continuation inline.
        let _driver = store.try_acquire_cook_driver("cook").unwrap().unwrap();
        assert_eq!(state(), CookContinuationState::Pending);
        store
            .lifecycle_store()
            .mutate_record("run", |record| {
                agent_task_lifecycle::set_run_state(
                    record,
                    homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                );
                true
            })
            .unwrap();

        store.settle_continuations_driven_inline("cook").unwrap();

        assert_eq!(state(), CookContinuationState::Completed);
        assert!(store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .is_none());
    }

    /// #20091: after a reboot a continuation claim's PID can name an unrelated
    /// live process. A claim taken under an earlier boot is abandoned, so the
    /// first reconcile pass after startup reclaims it instead of waiting for a
    /// progress timeout and fencing whatever process now holds that PID.
    #[test]
    fn a_continuation_claim_from_a_previous_boot_is_reclaimed() {
        if homeboy_core::process::boot_id().is_none() {
            return; // No boot evidence on this platform.
        }
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let claim_as = |owner_boot_id: Option<String>| {
            store
                .lifecycle_store()
                .rewrite_record_for_test("run", |record| {
                    let mut continuation = record.cook_continuation().cloned().unwrap();
                    continuation.work.as_mut().expect("continuation").stage =
                        CookContinuationStage::Claimed {
                            claim_identity: "pre-reboot".into(),
                            // A live PID: this very process.
                            owner_pid: std::process::id(),
                            owner_boot_id,
                            owner_start_identity: None,
                            cancel_requested: false,
                        };
                    record.set_cook_continuation_for_test(Some(continuation));
                })
                .unwrap();
        };

        claim_as(homeboy_core::process::boot_id());
        assert!(matches!(
            store.scheduled_continuation_gate("cook", "run"),
            ScheduledContinuationGate::HeldByLiveOwner
        ));

        claim_as(Some("previous-boot".into()));
        assert!(matches!(
            store.scheduled_continuation_gate("cook", "run"),
            ScheduledContinuationGate::Ready
        ));
        assert!(
            store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .is_some(),
            "the pre-reboot claim is reclaimable"
        );
    }

    /// #20960: a continuation recorded `Failed` without a claim after its
    /// candidate's gates passed is rearmed by the terminal continuation job,
    /// whose next pass publishes from the recorded verification. A second
    /// failure, or a candidate without passing gates, stops with a typed
    /// recoverable failure naming the `recover` command.
    #[test]
    fn failed_unclaimed_continuation_after_green_gates_publishes_without_regate() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use crate::agent_task_service::WorkJobStep;

            let context = homeboy_core::test_support::HermeticTestContext::new();
            let store = CookRecipeStore::new(context.path_roots());
            store.persist_recipe(&recipe()).unwrap();
            store.enqueue_terminal_continuation("cook", "run").unwrap();
            let lifecycle = store.lifecycle_store();
            let fail = || {
                lifecycle
                    .rewrite_record_for_test("run", |record| {
                        edit_continuation(record, |c| {
                            let work = c.work.as_mut().unwrap();
                            work.retries = MAX_CONTINUATION_RETRIES + 1;
                            work.stage = CookContinuationStage::Failed {
                                diagnostic: "cook continuation retry budget exhausted".into(),
                            };
                        });
                    })
                    .unwrap();
            };
            let run = |passes: &AtomicUsize| {
                crate::agent_task_service::run_terminal_cook_continuation(
                    &store,
                    "cook",
                    "run",
                    &|_| Ok(None),
                    |_, run_id| {
                        passes.fetch_add(1, Ordering::SeqCst);
                        // The pass replays the recorded passing promotion; no
                        // gate is re-run for it.
                        let record = lifecycle.read_record(run_id)?;
                        let promotion =
                            super::super::cook_promotion::persisted_promotion_from_record(
                                run_id, &record,
                            )?
                            .expect("recorded promotion");
                        assert!(promotion.applied_with_passing_verdict());
                        Ok((0, CookDisposition::Terminal, None))
                    },
                    Value::Null,
                    Value::Null,
                )
            };
            let passes = AtomicUsize::new(0);

            // Without passing gates there is nothing to publish: a typed stop.
            fail();
            let Err(error) = run(&passes) else {
                panic!("an unverified candidate is not rearmed");
            };
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            assert_eq!(error.details["class"], "agent_task.unclaimed_continuation");
            assert!(error.details["repair_command"]
                .as_str()
                .unwrap()
                .ends_with("agent-task recover cook"));
            assert_eq!(passes.load(Ordering::SeqCst), 0);

            record_passing_promotion(&lifecycle);
            assert!(
                super::super::cook_promotion::verified_unpublished_candidate(
                    &lifecycle.read_record("run").unwrap()
                )
            );
            fail();
            assert!(matches!(run(&passes), Ok(WorkJobStep::Continue { .. })));
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Pending,
                "the failed continuation is rearmed"
            );
            assert!(matches!(run(&passes), Ok(WorkJobStep::Complete(_))));
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Completed
            );

            // One automatic rearm: a repeat failure is left to the operator.
            fail();
            let Err(error) = run(&passes) else {
                panic!("a second failure is not rearmed");
            };
            assert_eq!(error.details["class"], "agent_task.unclaimed_continuation");
            assert_eq!(passes.load(Ordering::SeqCst), 1);
        });
    }

    fn record_passing_promotion(lifecycle: &agent_task_lifecycle::AgentTaskLifecycleStore) {
        lifecycle
            .record_promotion(
                "run",
                serde_json::json!({
                    "schema": "homeboy/agent-task-promotion-report/v1",
                    "status": "applied",
                    "source": {"kind": "aggregate", "task_id": "task", "run_id": "run"},
                    "to_worktree": "fixture@verified",
                    "target": {"worktree": "fixture@verified", "path": "/tmp"},
                    "candidate": {"base_sha": "a", "candidate_sha": "b", "tree_sha": "c"},
                    "deterministic_gates": [{
                        "id": "gate", "command": ["cargo", "test"],
                        "status": "succeeded", "exit_code": 0,
                    }],
                    "operator_notification": {"status": "completed", "message": "complete"},
                }),
            )
            .unwrap();
    }

    #[test]
    fn a_cancelled_continuation_completes_its_work_job_quietly() {
        use super::super::{
            run_terminal_cook_continuation, terminal_cook_supervision_step, WorkJobStep,
        };

        for claimed in [false, true] {
            homeboy_core::test_support::with_isolated_home(|_| {
                let store = CookRecipeStore::from_current_data_root().unwrap();
                let lifecycle = store.lifecycle_store();
                persist_recipe_run(&store, &lifecycle);
                store.enqueue_terminal_continuation("cook", "run").unwrap();
                assert!(terminal_cook_supervision_step(&store, "cook", "run")
                    .unwrap()
                    .is_none());
                let cancel =
                    || agent_task_lifecycle::cancel_run_in_store(&lifecycle, "cook", None).unwrap();
                let step = if claimed {
                    run_terminal_cook_continuation(
                        &store,
                        "cook",
                        "run",
                        &|_| Ok(None),
                        |_, _| {
                            cancel();
                            Ok((137, CookDisposition::Terminal, None))
                        },
                        Value::Null,
                        Value::Null,
                    )
                    .unwrap()
                } else {
                    cancel();
                    terminal_cook_supervision_step(&store, "cook", "run")
                        .unwrap()
                        .unwrap()
                };
                let WorkJobStep::Complete(result) = step else {
                    panic!("cancelled job did not finish")
                };
                assert_eq!(
                    result,
                    serde_json::json!({"cancelled": true, "claimed": claimed})
                );
                assert_eq!(
                    continuation_state_in_store(&store, "cook", "run").unwrap(),
                    CookContinuationState::Cancelled
                );
                let record = lifecycle.read_record("run").unwrap();
                assert!(record.controller_failure().is_none());
                assert_eq!(
                    record.cook_continuation_cancellation().as_deref(),
                    Some("Cook continuation cancelled")
                );
                assert!(lifecycle
                    .claim_cook_continuation_failed_notification("cook", "run")
                    .unwrap());
            });
        }
    }

    #[test]
    fn a_cancelled_verified_continuation_is_not_rearmed() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use super::super::{run_terminal_cook_continuation, WorkJobStep};

            let store = CookRecipeStore::from_current_data_root().unwrap();
            let lifecycle = store.lifecycle_store();
            persist_recipe_run(&store, &lifecycle);
            store.enqueue_terminal_continuation("cook", "run").unwrap();
            record_passing_promotion(&lifecycle);
            assert!(
                super::super::cook_promotion::verified_unpublished_candidate(
                    &lifecycle.read_record("run").unwrap()
                )
            );
            agent_task_lifecycle::cancel_run_in_store(&lifecycle, "cook", None).unwrap();
            let step = run_terminal_cook_continuation(
                &store,
                "cook",
                "run",
                &|_| Ok(None),
                |_, _| panic!("cancelled continuation ran a publication pass"),
                Value::Null,
                Value::Null,
            )
            .unwrap();
            assert!(matches!(step, WorkJobStep::Complete(result) if result["cancelled"] == true));
            assert!(!store
                .rearm_verified_terminal_continuation("cook", "run")
                .unwrap());
            assert_eq!(
                preflight_continuation_claim("cook", "run", true).unwrap(),
                CookContinuationState::Cancelled
            );
            claim_continuation_for_recovery_and_clear_failure_in_store(
                &store, &lifecycle, "cook", "run",
            )
            .unwrap()
            .expect("explicit recovery can claim cancelled work")
            .complete()
            .unwrap();
        });
    }

    /// #20153: at most one live terminal continuation worker per Cook. A
    /// worker started for another attempt while the first worker's pass runs
    /// exits at once, claiming nothing and running no pass.
    #[test]
    fn a_second_continuation_worker_for_a_cook_exits_while_the_first_runs() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let mut two_attempts = recipe();
        let mut second = two_attempts.attempts[0].clone();
        second.attempt = 2;
        second.run_id = "run-2".to_string();
        second.lineage = Some(super::super::cook_lineage::CookAttemptLineage::retry("run"));
        two_attempts.attempts.push(second);
        store.persist_recipe(&two_attempts).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        store
            .enqueue_terminal_continuation("cook", "run-2")
            .unwrap();

        let mut second_worker = None;
        let first = crate::agent_task_service::run_terminal_cook_continuation(
            &store,
            "cook",
            "run",
            &|_| Ok(None),
            |_, _| {
                second_worker = Some(std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let mut ran = false;
                            let step = crate::agent_task_service::run_terminal_cook_continuation(
                                &store,
                                "cook",
                                "run-2",
                                &|_| Ok(None),
                                |_, _| {
                                    ran = true;
                                    Ok((0, CookDisposition::Terminal, None))
                                },
                                Value::Null,
                                Value::Null,
                            );
                            (step, ran)
                        })
                        .join()
                        .unwrap()
                }));
                Ok((0, CookDisposition::Terminal, None))
            },
            Value::Null,
            Value::Null,
        );

        assert!(
            matches!(
                first,
                Ok(crate::agent_task_service::WorkJobStep::Complete(_))
            ),
            "the first worker's pass completes"
        );
        let (step, ran) = second_worker.expect("first pass ran");
        assert!(!ran, "a second worker ran a pass beside the live one");
        match step {
            Ok(crate::agent_task_service::WorkJobStep::Continue { progress, .. }) => {
                assert_eq!(progress["waiting_for"], "cook_driver_or_claim");
                assert_eq!(progress["driver_pid"], std::process::id().to_string());
            }
            Ok(_) => panic!("the second worker did not exit for the live one"),
            Err(error) => panic!("the second worker failed: {error:?}"),
        }
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run-2").unwrap(),
            CookContinuationState::Pending,
            "the second worker claimed nothing"
        );
    }

    #[test]
    fn terminal_annotation_preserves_enqueued_continuation() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let lifecycle = store.lifecycle_store();
        lifecycle
            .rewrite_record_for_test("run", |record| {
                record.set_cook_continuation_for_test(None);
                agent_task_lifecycle::set_run_state(
                    record,
                    homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                );
            })
            .unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        lifecycle
            .mutate_record("run", |record| {
                record.metadata_for_test().as_object_mut().unwrap().insert(
                    "lifecycle".into(),
                    serde_json::json!({"cleanup": {"status": "completed"}}),
                );
                true
            })
            .unwrap();
        assert!(matches!(
            work_of(&lifecycle.read_record("run").unwrap()).stage,
            CookContinuationStage::Pending { .. }
        ));
    }

    #[test]
    fn scheduled_claim_reconstructs_erased_terminal_continuation() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        store
            .lifecycle_store()
            .rewrite_record_for_test("run", |record| {
                record.set_cook_continuation_for_test(None);
                agent_task_lifecycle::set_run_state(
                    record,
                    homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                );
            })
            .unwrap();
        assert!(store
            .claim_scheduled_continuation_for("other-cook", "run")
            .is_err());
        assert!(matches!(
            store
                .claim_scheduled_continuation_for("cook", "run")
                .unwrap(),
            ScheduledContinuationClaim::Claimed(_)
        ));
    }

    #[test]
    fn stranded_pending_continuation_spends_retry_budget_and_keeps_failure() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let lifecycle = store.lifecycle_store();
        let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
            lifecycle.observation_db_path(),
        )
        .unwrap();
        for retry in 1..=MAX_CONTINUATION_RETRIES + 1 {
            let job = jobs.create("deterministically-failing-continuation");
            jobs.cancel(job.id, "worker stopped").unwrap();
            lifecycle
                .rewrite_record_for_test("run", |record| {
                    scheduled(record, job.id);
                    record.controller_record_for_test().failure =
                        Some(crate::agent_task_lifecycle::CookControllerFailure::new(
                            serde_json::json!({
                                "message": "worker stopped", "job_id": job.id.to_string(),
                            }),
                        ));
                })
                .unwrap();
            assert_eq!(
                store.enqueue_terminal_continuation("cook", "run").unwrap(),
                retry <= MAX_CONTINUATION_RETRIES,
            );
            let record = lifecycle.read_record("run").unwrap();
            assert_eq!(work_of(&record).retries, retry);
            assert_eq!(work_of(&record).generation, u64::from(retry));
            assert_eq!(
                record.controller_failure().unwrap().diagnostic["message"],
                "worker stopped"
            );
        }
        assert!(!store.enqueue_terminal_continuation("cook", "run").unwrap());
        let record = lifecycle.read_record("run").unwrap();
        assert_eq!(
            work_of(&record).stage,
            CookContinuationStage::Failed {
                diagnostic: "cook continuation retry budget exhausted".into()
            }
        );
    }

    #[test]
    fn daemon_sweep_rearms_stranded_terminal_continuation_without_operator() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let lifecycle = store.lifecycle_store();
        let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
            lifecycle.observation_db_path(),
        )
        .unwrap();
        let dead = jobs.create("stranded-continuation");
        jobs.cancel(dead.id, "worker stopped").unwrap();
        lifecycle
            .rewrite_record_for_test("run", |record| {
                agent_task_lifecycle::set_run_state(
                    record,
                    homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                );
                scheduled(record, dead.id);
                record.controller_record_for_test().failure =
                    Some(crate::agent_task_lifecycle::CookControllerFailure::new(
                        serde_json::json!({"message": "worker stopped"}),
                    ));
            })
            .unwrap();
        let mut submitted = 0;
        super::super::reconcile::reconcile_stranded_terminal_cooks(&lifecycle, |request| {
            assert_eq!(request["generation"], 1);
            submitted += 1;
            let replacement = jobs.create("replacement-continuation");
            assert_ne!(replacement.id, dead.id);
            WorkIntentReceipt::scheduled(replacement.id.to_string())
        })
        .unwrap();
        assert_eq!(submitted, 1);
        let intent = lifecycle
            .open_observation_readonly()
            .unwrap()
            .work_intent_by_id("terminal-cook:cook:run:1")
            .unwrap()
            .unwrap();
        assert_eq!(intent.payload["generation"], 1);
        let record = lifecycle.read_record("run").unwrap();
        assert_eq!(work_of(&record).generation, 1);
        assert_eq!(work_of(&record).retries, 1);
        assert!(store.terminal_continuation_superseded("run", 0));
        assert_ne!(
            record
                .daemon_run_owner(agent_task_lifecycle::RunOwnerRole::ContinuationScheduler)
                .unwrap()
                .job_id,
            dead.id.to_string()
        );
        assert_eq!(
            record.controller_failure().unwrap().diagnostic["message"],
            "worker stopped"
        );
        super::super::reconcile::reconcile_stranded_terminal_cooks(&lifecycle, |_| {
            panic!("a live replacement must not be rearmed")
        })
        .unwrap();
    }

    #[test]
    fn scheduled_gate_and_claim_wait_for_foreign_driver() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let other = store.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let driver = std::thread::spawn(move || {
            let _guard = other.try_acquire_cook_driver("cook").unwrap().unwrap();
            ready_tx.send(()).unwrap();
            exit_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        for stage in [
            CookContinuationStage::Pending {
                next_attempt_at: None,
                diagnostic: None,
            },
            CookContinuationStage::Claimed {
                claim_identity: "dead".into(),
                owner_pid: u32::MAX,
                owner_boot_id: None,
                owner_start_identity: None,
                cancel_requested: false,
            },
        ] {
            store
                .lifecycle_store()
                .rewrite_record_for_test("run", |record| {
                    edit_continuation(record, |c| c.work.as_mut().unwrap().stage = stage);
                })
                .unwrap();
            assert_eq!(
                store.scheduled_continuation_gate("cook", "run"),
                ScheduledContinuationGate::HeldByLiveOwner
            );
            assert!(store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .is_none());
        }
        exit_tx.send(()).unwrap();
        driver.join().unwrap();
        assert_eq!(
            store.scheduled_continuation_gate("cook", "run"),
            ScheduledContinuationGate::Ready
        );
        assert!(store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .is_some());
    }

    #[test]
    fn dropped_continuation_claim_is_retried_even_while_owner_process_remains_alive() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .expect("claim pending continuation");

        // Models a panic or abandoned controller worker in the still-live
        // daemon process: process-PID liveness alone cannot reclaim this claim.
        drop(claim);
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Pending
        );
        let retry = work_of(&store.lifecycle_store().read_record("run").unwrap());
        assert_eq!(
            retry.stage,
            CookContinuationStage::Pending {
                next_attempt_at: None,
                diagnostic: Some(
                    "Cook continuation worker exited before recording a result; retry scheduled"
                        .into()
                ),
            }
        );
        assert_eq!((retry.retries, retry.generation), (1, 1));
        assert!(store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .is_some());
    }

    /// A retryable continuation failure must space its next *automatic* attempt
    /// (#15831). Each retry derives a new work intent immediately, so without a
    /// deadline the daemon burned the whole retry budget within about a second
    /// and left a gate-passing candidate stranded at `candidate_recoverable`.
    /// Explicit operator claims stay immediate.
    #[test]
    fn retryable_continuation_failure_spaces_only_automatic_reclaims() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let lifecycle_store =
            agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();

        let ScheduledContinuationClaim::Claimed(claim) = store
            .claim_scheduled_continuation_for("cook", "run")
            .unwrap()
        else {
            panic!("a fresh pending continuation is claimable at once");
        };
        claim.retry().unwrap();

        let continuation = work_of(&lifecycle_store.read_record("run").unwrap());
        assert!(matches!(
            continuation.stage,
            CookContinuationStage::Pending { .. }
        ));
        assert_eq!(continuation.generation, 1);
        let wait = continuation_retry_wait(Some(&continuation)).expect("retry deadline");
        assert!(wait > Duration::from_secs(30) && wait <= Duration::from_secs(60));

        // Automatic consumers wait.
        assert!(matches!(
            store
                .claim_scheduled_continuation_for("cook", "run")
                .unwrap(),
            ScheduledContinuationClaim::RetryAfter(_)
        ));
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Pending
        );

        // Once the deadline passes the scheduled consumer claims it again and
        // the claim clears the deadline.
        lifecycle_store
            .rewrite_record_for_test("run", |record| {
                edit_continuation(record, |c| {
                    c.work.as_mut().unwrap().stage = CookContinuationStage::Pending {
                        next_attempt_at: Some("2020-01-01T00:00:00Z".parse().unwrap()),
                        diagnostic: None,
                    };
                });
            })
            .unwrap();
        let ScheduledContinuationClaim::Claimed(claim) = store
            .claim_scheduled_continuation_for("cook", "run")
            .unwrap()
        else {
            panic!("an elapsed deadline is claimable");
        };
        assert!(matches!(
            work_of(&lifecycle_store.read_record("run").unwrap()).stage,
            CookContinuationStage::Claimed { .. }
        ));
        claim.retry().unwrap();

        // An explicit operator `agent-task recover` ignores the automatic backoff.
        assert!(store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .is_some());
    }

    /// The backoff grows with each retry and is bounded.
    #[test]
    fn continuation_retry_deadline_grows_and_is_bounded() {
        let wait = |retries| {
            continuation_retry_wait(Some(&CookContinuationWork {
                cook_id: "cook".into(),
                stage: CookContinuationStage::Pending {
                    next_attempt_at: Some(continuation_retry_deadline(retries)),
                    diagnostic: None,
                },
                retries,
                generation: 0,
                verified_rearms: 0,
            }))
            .expect("future deadline")
        };
        assert!(wait(1) <= Duration::from_secs(60));
        assert!(wait(2) > Duration::from_secs(60) && wait(2) <= Duration::from_secs(120));
        assert!(wait(3) > Duration::from_secs(120) && wait(3) <= Duration::from_secs(240));
        assert!(wait(20) <= Duration::from_secs(600));
    }

    /// An exhausted retry budget leaves an inspectable diagnostic that the
    /// automatic consumer announces instead of stopping silently (#15831).
    #[test]
    fn exhausted_continuation_reports_its_failure_diagnostic() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        assert_eq!(
            failed_continuation_diagnostic_in_store(&store, "run").unwrap(),
            None
        );
        for _ in 0..=MAX_CONTINUATION_RETRIES {
            store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .expect("retry remains claimable by an explicit consumer")
                .retry()
                .unwrap();
        }
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Failed
        );
        assert_eq!(
            failed_continuation_diagnostic_in_store(&store, "run")
                .unwrap()
                .as_deref(),
            Some("cook continuation retry budget exhausted")
        );
    }

    /// #20238: an attempt a `-transport-retry` run replaced is superseded.
    /// However its continuation pass settles, it completes without spending
    /// the retry budget or sending a needs-attention alert, and its status
    /// names the successor. The same holds for a finished attempt whose
    /// follow-up attempt is running (#21187). An attempt with no successor, or
    /// whose follow-up never started, still alerts.
    #[test]
    fn superseded_attempt_settles_without_alerting() {
        #[derive(Clone, Copy, PartialEq)]
        enum Successor {
            None,
            TransportRetry,
            FollowUpRunning,
            FollowUpUnrecorded,
            FollowUpQueued,
            FollowUpFailedToStart,
        }
        type Settle = fn(ClaimedCookContinuation);
        let retry: Settle = |claim| claim.retry().unwrap();
        let fail: Settle = |claim| claim.fail("transport dropped").unwrap();
        // What a pass reports while the runner owns the Cook's next attempt.
        let in_flight: Settle = |claim| {
            CookRecipeStore::from_current_data_root()
                .unwrap()
                .lifecycle_store()
                .read_record(&claim.continuation().run_id)
                .map(|record| continuation_decision(&record, &Ok((0, CookDisposition::InFlight))))
                .and_then(|decision| settle_continuation(claim, decision))
                .unwrap()
        };
        let cases: [(&str, Successor, Settle); 10] = [
            ("retry", Successor::TransportRetry, retry),
            ("fail", Successor::TransportRetry, fail),
            ("abandoned", Successor::TransportRetry, drop),
            ("unreplaced", Successor::None, fail),
            ("unreplaced-budget", Successor::None, retry),
            ("follow-up-running", Successor::FollowUpRunning, in_flight),
            ("follow-up-running-fail", Successor::FollowUpRunning, fail),
            ("follow-up-unrecorded", Successor::FollowUpUnrecorded, retry),
            ("follow-up-queued", Successor::FollowUpQueued, retry),
            (
                "follow-up-unstarted",
                Successor::FollowUpFailedToStart,
                fail,
            ),
        ];
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut manifest: homeboy_extension_contract::ExtensionManifest =
                serde_json::from_value(serde_json::json!({
                    "name": "Test transport", "version": "1.0.0",
                    "notification_transports": [{
                        "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                        "id": "test.cook",
                        "command": homeboy_core::test_support::confirming_transport_command(),
                    }]
                }))
                .unwrap();
            manifest.id = "cook-notify-test".to_string();
            homeboy_core::config::save(&manifest).unwrap();
            let mut config = homeboy_core::defaults::load_config();
            config.notifications.default_transport = Some("test.cook".to_string());
            homeboy_core::defaults::save_config(&config).unwrap();

            let store = CookRecipeStore::from_current_data_root().unwrap();
            let lifecycle = store.lifecycle_store();
            for (name, kind, settle) in cases {
                let cook_id = format!("cook-{name}");
                let run_id = format!("{cook_id}-attempt-1-48453768");
                let mut recipe = recipe();
                recipe.cook_id = cook_id.clone();
                recipe.attempts[0].run_id = run_id.clone();
                let plan = recipe.attempts[0].plan.clone();
                store.persist_recipe(&recipe).unwrap();
                lifecycle
                    .submit_plan_with_runtime_admission(&plan, &run_id, |_| {
                        Ok(serde_json::json!({}))
                    })
                    .unwrap();
                agent_task_lifecycle::record_cook_attempt_in_store(
                    &lifecycle, &cook_id, 1, &run_id,
                )
                .unwrap();
                // The Cook driver lives while the attempt ends: its transport
                // drops, or it finishes without a change.
                let driver = store.try_acquire_cook_driver(&cook_id).unwrap();
                if matches!(kind, Successor::None | Successor::TransportRetry) {
                    agent_task_lifecycle::record_pre_execution_failure_in_store(
                        &lifecycle,
                        &run_id,
                        &plan,
                        "lab_handoff",
                        &Error::internal_unexpected("transport dropped"),
                    )
                    .unwrap();
                } else {
                    lifecycle
                        .record_run_aggregate(&run_id, &plan, &succeeded_aggregate(&plan))
                        .unwrap();
                }
                drop(driver);
                store
                    .enqueue_terminal_continuation(&cook_id, &run_id)
                    .unwrap();
                let successor = match kind {
                    Successor::TransportRetry => super::super::next_transport_retry_run_id(&run_id),
                    _ => format!("{cook_id}-attempt-2-3635843e"),
                };
                match kind {
                    Successor::None => {}
                    Successor::TransportRetry => {
                        store
                            .record_recipe_attempt_replacement(&cook_id, &run_id, &successor)
                            .unwrap();
                    }
                    _ => {
                        record_recipe_attempt_with_lineage_in_store(
                            &store,
                            &cook_id,
                            2,
                            &successor,
                            &plan,
                            Some(super::super::cook_lineage::CookAttemptLineage {
                                source_run_id: run_id.clone(),
                                kind: super::super::cook_lineage::CookLineageKind::GateFix,
                                source_patch_sha256: None,
                            }),
                        )
                        .unwrap();
                    }
                }
                if matches!(
                    kind,
                    Successor::FollowUpRunning
                        | Successor::FollowUpQueued
                        | Successor::FollowUpFailedToStart
                ) {
                    lifecycle
                        .submit_plan_with_runtime_admission(&plan, &successor, |_| {
                            Ok(serde_json::json!({}))
                        })
                        .unwrap();
                    agent_task_lifecycle::record_cook_attempt_in_store(
                        &lifecycle, &cook_id, 2, &successor,
                    )
                    .unwrap();
                }
                if kind == Successor::FollowUpRunning {
                    agent_task_lifecycle::record_detached_lab_run(
                        agent_task_lifecycle::DetachedLabRunRecord {
                            run_id: &successor,
                            runner_id: "fixture-lab",
                            runner_job_id: "accepted-daemon-job",
                            remote_workspace: "/runner/workspace",
                            remote_command: &["homeboy".to_string()],
                        },
                    )
                    .unwrap();
                }
                if kind == Successor::FollowUpFailedToStart {
                    // The pass that dispatched it still drives the Cook.
                    let _driver = store.try_acquire_cook_driver(&cook_id).unwrap();
                    agent_task_lifecycle::record_pre_execution_failure_in_store(
                        &lifecycle,
                        &successor,
                        &plan,
                        "lab_handoff",
                        &Error::internal_unexpected("runner refused"),
                    )
                    .unwrap();
                }
                let superseded =
                    matches!(kind, Successor::TransportRetry | Successor::FollowUpRunning);

                // Process the continuation until it settles or its budget ends.
                for _ in 0..=MAX_CONTINUATION_RETRIES {
                    let Some(claim) = store.claim_continuation_for(&cook_id, &run_id).unwrap()
                    else {
                        break;
                    };
                    settle(claim);
                }
                // The daemon's supervising work job is what announces a stop.
                let _ = super::super::terminal_cook_supervision_step(&store, &cook_id, &run_id);

                let work = work_of(&lifecycle.read_record(&run_id).unwrap());
                let announced = !lifecycle
                    .claim_cook_continuation_failed_notification(&cook_id, &run_id)
                    .unwrap();
                let blocker = crate::orchestration::run_exact_from_current_environment(&run_id)
                    .unwrap()
                    .blocker
                    .map(|blocker| blocker.message);
                let superseded_by = format!("superseded by {successor}");
                if superseded {
                    assert_eq!(work.stage, CookContinuationStage::Completed, "{name}");
                    assert_eq!(work.retries, 0, "{name}: no retry budget spent");
                    assert!(!announced, "{name}: no needs-attention alert");
                    assert_eq!(blocker.as_deref(), Some(superseded_by.as_str()), "{name}");
                } else {
                    assert!(
                        matches!(work.stage, CookContinuationStage::Failed { .. }),
                        "{name}"
                    );
                    assert!(announced, "{name}: an unreplaced stop still alerts");
                    assert_ne!(blocker.as_deref(), Some(superseded_by.as_str()), "{name}");
                }
            }
        });
    }

    fn record_feedback_candidate(record: &mut agent_task_lifecycle::AgentTaskRunRecord) {
        let artifacts = super::super::CookDeliveryArtifacts {
            promotion: Some(
                serde_json::json!({"status": "applied", "candidate": {"base_sha": "base", "candidate_sha": "candidate-a", "tree_sha": "tree"}}),
            ),
            ..Default::default()
        };
        let delivery = super::super::CookDelivery::project(&artifacts, None);
        record
            .cook_delivery_for_test()
            .store(delivery.as_ref(), &Default::default());
    }

    #[test]
    fn verification_only_continuation_keeps_feedback_pending() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        persist_recipe_run(&store, &lifecycle_store);
        lifecycle_store
            .rewrite_record_for_test("run", |record| {
                record_feedback_candidate(record);
                record.set_provider_execution_for_test(
                    crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                );
            })
            .unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let feedback_store = crate::agent_task_feedback::CookFeedbackStore::new(
            context.path_roots().data().to_path_buf(),
        );
        feedback_store
            .submit(
                "cook",
                "candidate-a",
                "reviewer",
                "markdown",
                "must not be lost",
                "review-2",
            )
            .unwrap();
        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .unwrap();
        store
            .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, _| {
                Ok((0, CookDisposition::InFlight))
            })
            .unwrap();
        assert_eq!(
            feedback_store.list("cook").unwrap()[0].state,
            crate::agent_task_feedback::FeedbackState::Pending
        );
    }

    #[test]
    fn continuation_reconstructs_persisted_retry_intent_and_resolved_budget() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let mut persisted = recipe();
        persisted.attempts[0].plan.options.execution_budget =
            crate::agent_task_scheduler::AgentTaskExecutionBudget::new(3, 1, 1);
        persisted.retry_budget["max_attempts"] = serde_json::json!(2);
        persisted.retry_budget["execution_budget"] = serde_json::json!({
            "version": 1,
            "deadline_unix_ms": null,
            "max_provider_executions": 3,
            "max_same_provider_retries": 1,
            "max_provider_rotations": 1,
        });
        persisted.retry_budget["policy"] = serde_json::json!({
            "operator_intent": { "max_attempts": 2, "max_provider_executions": null, "max_same_provider_retries": null },
            "resolved": { "max_attempts": 2, "max_provider_executions": 3, "max_same_provider_retries": 1, "max_provider_rotations": 1 },
            "requested": { "max_attempts": 2, "max_provider_executions": 3, "max_same_provider_retries": 1, "max_provider_rotations": 1 },
            "effective": { "max_attempts": 2, "max_provider_executions": 3, "max_same_provider_retries": 1, "max_provider_rotations": 1 },
        });
        store.persist_recipe(&persisted).unwrap();

        let options = reconstruct_options(&store.load_recipe("cook").unwrap())
            .expect("continuation reconstructs persisted policy");
        assert_eq!(options.retry_policy.max_attempts, 2);
        assert_eq!(
            options
                .identity
                .initial_plan
                .options
                .execution_budget
                .max_provider_executions,
            3
        );
        assert_eq!(
            store.load_recipe("cook").unwrap().retry_budget["policy"]["resolved"]
                ["max_provider_rotations"],
            1
        );
        // #15681 made configured provider rotation unconditional: rotations
        // are never clamped, so the persisted policy no longer carries a
        // `truncated` budget.
        assert!(store.load_recipe("cook").unwrap().retry_budget["policy"]
            .get("truncated")
            .is_none());
    }

    #[test]
    fn durable_queue_deduplicates_and_survives_consumer_restart() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        assert!(store.enqueue_terminal_continuation("cook", "run").unwrap());
        assert!(!store.enqueue_terminal_continuation("cook", "run").unwrap());
        let first = claim_next_from(&store)
            .unwrap()
            .expect("durable queued continuation");
        assert_eq!(
            first.continuation(),
            &AgentTaskCookContinuation {
                cook_id: "cook".into(),
                run_id: "run".into()
            }
        );
        assert!(claim_next_from(&store).unwrap().is_none());
    }

    #[test]
    fn targeted_claim_does_not_consume_another_cooks_continuation() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let mut other = recipe();
        other.cook_id = "other".to_string();
        other.attempts[0].run_id = "other-run".to_string();
        store.persist_recipe(&recipe()).unwrap();
        store.persist_recipe(&other).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        store
            .enqueue_terminal_continuation("other", "other-run")
            .unwrap();

        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .expect("targeted continuation");
        assert_eq!(claim.continuation().cook_id, "cook");
        claim.complete().unwrap();
        assert_eq!(
            store
                .claim_continuation_for("other", "other-run")
                .unwrap()
                .expect("other continuation remains pending")
                .continuation()
                .run_id,
            "other-run"
        );
    }

    #[test]
    fn lifecycle_continuation_cannot_be_observed_under_another_cook() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();

        let error = continuation_state_in_store(&store, "other-cook", "run").unwrap_err();
        assert!(error.message.contains("different Cook"));
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Pending
        );
    }

    #[test]
    fn consumer_advances_the_claimed_attempt_and_completed_work_never_replays() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let mut observed = None;
        assert_eq!(
            consume_next_from(&store, |cook_id, run_id| {
                observed = Some((cook_id.to_string(), run_id.to_string()));
                Ok((0, CookDisposition::Terminal))
            })
            .unwrap(),
            Some(0)
        );
        let (cook_id, run_id) = observed.expect("normal cook hook received the attempt identity");
        assert_eq!(cook_id, "cook");
        assert_eq!(run_id, "run");
        assert!(!store.enqueue_terminal_continuation("cook", "run").unwrap());
        assert!(
            consume_next_from(&store, |_, _| panic!("completed continuation replayed"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn explicit_recovery_rearms_failed_continuation_but_not_completed_work() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let recipe = recipe();
        store.persist_recipe(&recipe).unwrap();
        lifecycle_store
            .submit_plan_with_runtime_admission(&recipe.attempts[0].plan, "run", |_| {
                Ok(serde_json::json!({}))
            })
            .expect("materialize run record");
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        claim_next_from(&store)
            .unwrap()
            .unwrap()
            .fail("wrong controller runtime")
            .unwrap();

        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Failed
        );
        assert!(!store.enqueue_terminal_continuation("cook", "run").unwrap());
        agent_task_lifecycle::record_cook_controller_failure_in_store(
            &lifecycle_store,
            "run",
            &serde_json::json!({ "code": "controller.failure", "message": "stale" }),
        )
        .expect("persist controller failure");
        let claim = claim_continuation_for_recovery_and_clear_failure_in_store(
            &store,
            &lifecycle_store,
            "cook",
            "run",
        )
        .unwrap()
        .expect("explicit recovery rearmed the failed continuation");
        let rearmed = agent_task_lifecycle::exact_record_in_store(&lifecycle_store, "run")
            .expect("read rearmed record");
        assert!(
            rearmed.controller_failure().is_none(),
            "a durable rearm clears the stale controller cause before later terminal phases"
        );
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Claimed
        );
        assert_eq!(work_of(&rearmed).retries, 0);
        claim.complete().unwrap();

        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Completed
        );
        assert!(claim_continuation_for_recovery_and_clear_failure_in_store(
            &store,
            &lifecycle_store,
            "cook",
            "run",
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn continuation_preflight_observes_claim_and_rearm_without_renaming_queue_state() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = CookRecipeStore::from_current_data_root().unwrap();
            store.persist_recipe(&recipe()).unwrap();
            store.enqueue_terminal_continuation("cook", "run").unwrap();

            assert_eq!(
                preflight_continuation_claim("cook", "run", false).unwrap(),
                CookContinuationState::Pending
            );
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Pending
            );
            claim_next_from(&store)
                .unwrap()
                .unwrap()
                .fail("fixture failure")
                .unwrap();
            assert_eq!(
                preflight_continuation_claim("cook", "run", true).unwrap(),
                CookContinuationState::Failed
            );
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Failed
            );
        });
    }

    #[test]
    fn continuation_preflight_rejects_a_live_execution_step_owner() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = CookRecipeStore::from_current_data_root().unwrap();
            let lifecycle_store = store.lifecycle_store();
            store.persist_recipe(&recipe()).unwrap();
            lifecycle_store
                .submit_plan_with_runtime_admission(&recipe().attempts[0].plan, "run", |_| {
                    Ok(serde_json::json!({}))
                })
                .unwrap();
            store.enqueue_terminal_continuation("cook", "run").unwrap();
            agent_task_lifecycle::rewrite_record_for_test("run", |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
                agent_task_lifecycle::record_execution_step_fixture(record, "cook");
            })
            .unwrap();

            let error = preflight_continuation_claim("cook", "run", false)
                .expect_err("active supervisor must retain continuation ownership");
            assert!(error.message.contains("controller supervisor is active"));
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Pending
            );
        });
    }

    #[test]
    fn finalization_receipt_bypasses_stale_promotion_during_continuation_reconciliation() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let recipe = recipe();
        store.persist_recipe(&recipe).unwrap();
        let mut record = lifecycle_store
            .submit_plan_with_runtime_admission(&recipe.attempts[0].plan, "run", |_| {
                Ok(serde_json::json!({}))
            })
            .unwrap();
        record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            record.cook_delivery_for_test(),
            "/promotion",
            serde_json::json!({ "status": "applied" }),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            record.cook_delivery_for_test(),
            "/finalization",
            serde_json::json!({ "status": "review_ready" }),
        );
        lifecycle_store.write_record(&record).unwrap();

        let reconciled = reconcile_recipe_attempt_for_continuation_in_stores(
            &store,
            &lifecycle_store,
            &recipe,
            "run",
        )
        .expect("execution reconciliation honors finalization receipt");
        assert_eq!(
            reconciled
                .cook_delivery()
                .artifacts()
                .finalization
                .as_ref()
                .unwrap()["status"],
            "review_ready"
        );
        let (preflight, aggregate) =
            preflight_recipe_attempt_for_continuation_in_store(&lifecycle_store, &recipe, "run")
                .expect("read-only reconciliation honors finalization receipt");
        assert_eq!(
            preflight
                .cook_delivery()
                .artifacts()
                .finalization
                .as_ref()
                .unwrap()["status"],
            "review_ready"
        );
        assert!(aggregate.is_none());
    }

    #[test]
    fn continuation_projection_preflight_renders_the_injected_placement() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (recipe, plan) = persist_recipe_run(&store, &lifecycle_store);
        lifecycle_store
            .rewrite_record_for_test("run", |record| {
                let identity = homeboy_lab_contract::ExecutionPlacementIdentity {
                    repository: "fixture".to_string(),
                    workspace: "fixture".to_string(),
                    task: "task".to_string(),
                    candidate: None,
                    base: None,
                };
                record.adopt_execution_placement(
                    &crate::agent_task_lifecycle::SealedWrite::for_test(),
                    homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
                        "fixture",
                        "v1",
                        identity,
                        homeboy_lab_contract::Placement::Local,
                    ),
                    crate::agent_task_lifecycle::ExecutionPlacementSource::Route,
                );
            })
            .unwrap();
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
            id: "unprojected-transcript".to_string(),
            kind: "transcript".to_string(),
            ..Default::default()
        });
        agent_task_lifecycle::record_run_aggregate_in_store(
            &lifecycle_store,
            "run",
            &plan,
            &aggregate,
        )
        .unwrap();

        let reconciling = reconcile_recipe_attempt_for_continuation_in_stores(
            &store,
            &lifecycle_store,
            &recipe,
            "run",
        )
        .expect_err("unprojected transcript blocks continuation reconciliation");
        let observing =
            preflight_recipe_attempt_for_continuation_in_store(&lifecycle_store, &recipe, "run")
                .expect_err("unprojected transcript blocks continuation observation");

        for error in [reconciling, observing] {
            assert!(
                error.details["tried"]
                    .as_array()
                    .is_some_and(|tried| tried.iter().any(|remediation| remediation
                        .as_str()
                        .is_some_and(|remediation| remediation
                            .contains("homeboy --placement local agent-task recover run")))),
                "{:?}",
                error.details
            );
        }
    }

    /// A claim whose owner died is recoverable work. Recovery is decided from
    /// the record at claim time, so no sweep has to rename queue entries first.
    #[test]
    fn dead_claim_is_observed_pending_and_reclaimed() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .expect("targeted continuation");
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Claimed
        );
        drop(claim);

        lifecycle_store
            .rewrite_record_for_test("run", |record| {
                edit_continuation(record, |c| {
                    c.work.as_mut().expect("continuation").stage = CookContinuationStage::Claimed {
                        claim_identity: "dead".into(),
                        owner_pid: u32::MAX,
                        owner_boot_id: None,
                        owner_start_identity: None,
                        cancel_requested: false,
                    };
                });
            })
            .unwrap();

        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Pending
        );
        let reclaimed = claim_next_from(&store)
            .unwrap()
            .expect("dead claim is reclaimable");
        assert_eq!(reclaimed.continuation().run_id, "run");
    }

    /// Continuation state lives on the run record, so a Cook attempt whose
    /// record is missing is reconstructed from the recipe that owns its plan
    /// rather than stranding recoverable work.
    #[test]
    fn recipe_reconstructs_a_missing_run_record_and_keeps_recovery_working() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        store.persist_recipe(&recipe()).unwrap();
        assert!(
            !agent_task_lifecycle::run_record_exists_in_store(&lifecycle_store, "run").unwrap()
        );

        store.enqueue_terminal_continuation("cook", "run").unwrap();

        let record = lifecycle_store
            .read_record("run")
            .expect("reconstructed record");
        assert_eq!(
            record.metadata()["reconstructed_from_recipe"]["cook_id"],
            "cook"
        );
        assert_eq!(record.cook_id(), Some("cook"));

        let claim = store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .expect("targeted continuation");
        assert_eq!(
            store
                .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, _| Ok((
                    7,
                    CookDisposition::Terminal
                )))
                .unwrap(),
            7
        );
        assert_eq!(
            continuation_state_in_store(&store, "cook", "run").unwrap(),
            CookContinuationState::Failed
        );
        let failed = lifecycle_store.read_record("run").expect("failed record");
        assert!(matches!(
            work_of(&failed).stage,
            CookContinuationStage::Failed { diagnostic } if diagnostic.contains("status 7")
        ));

        assert!(claim_continuation_for_recovery_and_clear_failure_in_store(
            &store,
            &lifecycle_store,
            "cook",
            "run",
        )
        .unwrap()
        .is_some());
    }

    /// #16514: a pass that re-projects its own terminal result asks to enqueue
    /// its own run while still holding the claim. Whoever owns the claim, that
    /// queues nothing: the pass ends once instead of re-driving a settled Cook.
    #[test]
    fn claimed_continuation_is_not_requeued_by_its_own_pass() {
        for own_claim in [true, false] {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let (store, lifecycle_store) = rooted_stores(&context);
            store.persist_recipe(&recipe()).unwrap();
            assert!(store.enqueue_terminal_continuation("cook", "run").unwrap());
            let generation = |store: &agent_task_lifecycle::AgentTaskLifecycleStore| {
                work_of(&store.read_record("run").unwrap()).generation
            };
            let before = generation(&lifecycle_store);
            let claim = store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .expect("targeted continuation");
            if !own_claim {
                lifecycle_store
                    .rewrite_record_for_test("run", |record| {
                        edit_continuation(record, |c| {
                            if let CookContinuationStage::Claimed { owner_pid, .. } =
                                &mut c.work.as_mut().expect("continuation").stage
                            {
                                *owner_pid = std::process::id() + 1;
                            }
                        });
                    })
                    .unwrap();
            }

            assert_eq!(
                store
                    .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, _| {
                        assert!(!store.enqueue_terminal_continuation("cook", "run").unwrap());
                        Ok((1, CookDisposition::Terminal))
                    },)
                    .unwrap(),
                1,
                "own_claim={own_claim}"
            );
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                CookContinuationState::Failed,
                "own_claim={own_claim}"
            );
            assert_eq!(
                generation(&lifecycle_store),
                before,
                "own_claim={own_claim}"
            );
        }
    }

    #[test]
    fn rearmed_continuation_from_an_older_runtime_is_consumed() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let mut historical = recipe();
        historical.runtime_generation = "homeboy 0.291.2+96820fe8cc53".to_string();
        store.persist_recipe(&historical).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        claim_next_from(&store)
            .unwrap()
            .unwrap()
            .fail("wrong controller runtime")
            .unwrap();

        let claim = claim_continuation_for_recovery_and_clear_failure_in_store(
            &store,
            &lifecycle_store,
            "cook",
            "run",
        )
        .unwrap()
        .unwrap();
        let exit_code = store
            .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, _| {
                Ok((0, CookDisposition::InFlight))
            })
            .expect("the recorded runtime generation no longer pins continuation");

        assert_eq!(exit_code, 0);
        assert!(
            store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .is_some(),
            "a pass without a terminal report must remain reclaimable"
        );
    }

    #[test]
    fn continuation_uses_pass_disposition_when_terminal_progress_is_on_detached_child() {
        for disposition in [CookDisposition::Terminal, CookDisposition::InFlight] {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let (store, lifecycle_store) = rooted_stores(&context);
            let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
            store.enqueue_terminal_continuation("cook", "run").unwrap();
            let claim = store
                .claim_continuation_for("cook", "run")
                .unwrap()
                .unwrap();
            let exit_code = store
                .consume_claimed_with_dispatcher(claim, &|_| Ok(None), |_, run_id| {
                    assert_eq!(run_id, "run");
                    lifecycle_store.submit_plan_with_runtime_admission(
                        &plan,
                        "detached-child",
                        |_| Ok(serde_json::json!({})),
                    )?;
                    lifecycle_store.rewrite_record_for_test("detached-child", |record| {
                        record.cook_progress_for_test().phase = disposition.phase().into();
                    })?;
                    // Exit zero alone cannot distinguish settlement from handoff.
                    Ok((0, disposition))
                })
                .unwrap();
            assert_eq!(exit_code, 0);
            assert!(lifecycle_store
                .read_record("run")
                .unwrap()
                .cook_progress()
                .is_none());
            assert_eq!(
                continuation_state_in_store(&store, "cook", "run").unwrap(),
                if disposition.is_terminal() {
                    CookContinuationState::Completed
                } else {
                    CookContinuationState::Pending
                }
            );
            assert_eq!(
                store
                    .claim_continuation_for("cook", "run")
                    .unwrap()
                    .is_some(),
                !disposition.is_terminal()
            );
        }
    }

    /// Stays on `with_isolated_home` (#7505). This is the only test here that
    /// both materializes a lifecycle record for `run` and then consumes the
    /// continuation, so it is the only one whose behavior actually changes when
    /// the home is not repointed: `consume_claimed_with_dispatcher_policy` gates
    /// `reconcile_recipe_attempt_for_continuation` on the *ambient*
    /// `agent_task_lifecycle::run_record_exists`. Rooted, that predicate would
    /// read an installation with no `run` record, quietly skipping the
    /// reconciliation branch this test currently exercises — the assertions
    /// would still pass, over less code. Closing this means rooting
    /// `consume_claimed_with_dispatcher_policy`'s lifecycle reach, which is its
    /// own slice.
    #[test]
    fn status_only_enqueues_and_never_invokes_the_consumer() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = CookRecipeStore::from_current_data_root().expect("Cook store");
            let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
            let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
            let aggregate = succeeded_aggregate(&plan);
            crate::agent_task_lifecycle::record_run_aggregate("run", &plan, &aggregate).unwrap();
            let executions = AtomicUsize::new(0);

            crate::agent_task_lifecycle::reconcile_status("run").unwrap();

            let record = crate::agent_task_lifecycle::reconcile_status("run").unwrap();
            let continuation = record.cook_continuation().expect("queued continuation");
            assert!(matches!(
                continuation.work.as_ref().map(|work| &work.stage),
                Some(CookContinuationStage::Pending { .. })
            ));
            assert_eq!(continuation.scheduler, None);

            assert_eq!(executions.load(Ordering::SeqCst), 0);
            assert_eq!(
                consume_next_from(&store, |_, _| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok((0, CookDisposition::Terminal))
                })
                .unwrap(),
                Some(0)
            );
            assert_eq!(executions.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn status_exposes_failed_artifact_projection_as_a_continuation_phase() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
        // `with_isolated_home` handed the body its home tempdir; the hermetic
        // context's root is that same directory.
        let patch = context.root().join("candidate.patch");
        fs::write(&patch, b"candidate").expect("write candidate patch");
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
            schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
            id: "patch".to_string(),
            kind: "patch".to_string(),
            name: None,
            label: None,
            role: None,
            semantic_key: None,
            path: Some(patch.display().to_string()),
            url: None,
            mime: Some("text/x-patch".to_string()),
            size_bytes: Some(9),
            sha256: Some("0".repeat(64)),
            metadata: serde_json::json!({ "executor_artifact_finalized": true }),
        });
        crate::agent_task_lifecycle::record_run_aggregate_in_store(
            &lifecycle_store,
            "run",
            &plan,
            &aggregate,
        )
        .unwrap();

        let record = crate::agent_task_lifecycle::reconcile_status_in_store(
            &lifecycle_store,
            "run",
            crate::agent_task_lifecycle::AgentTaskStatusOptions::default(),
            false,
        )
        .unwrap()
        .record;

        // The projection owns its status; the continuation names only why
        // scheduling stopped.
        assert!(matches!(
            record.terminal_evidence().artifact_projection,
            Some(crate::agent_task_lifecycle::ArtifactProjection::Failed(_))
        ));
        assert!(matches!(
            record
                .cook_continuation()
                .and_then(|c| c.scheduler.as_ref()),
            Some(CookContinuationScheduler::AwaitingArtifactProjection { .. })
        ));
        assert!(store
            .claim_continuation_for("cook", "run")
            .unwrap()
            .is_none());
    }

    #[test]
    fn concurrent_consumers_execute_one_continuation_once() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        store.enqueue_terminal_continuation("cook", "run").unwrap();
        let executions = AtomicUsize::new(0);

        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                consume_next_from(&store, |_, _| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok((0, CookDisposition::Terminal))
                })
                .unwrap()
            });
            let second = scope.spawn(|| {
                consume_next_from(&store, |_, _| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    Ok((0, CookDisposition::Terminal))
                })
                .unwrap()
            });
            [first.join().unwrap(), second.join().unwrap()]
        });

        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(
            results.iter().filter(|result| **result == Some(0)).count(),
            1
        );
        assert_eq!(results.iter().filter(|result| result.is_none()).count(), 1);
    }

    #[test]
    fn retry_attempts_are_appended_idempotently_before_scheduling() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        store.persist_recipe(&recipe()).unwrap();
        let mut retry_plan = recipe().attempts[0].plan.clone();
        retry_plan.plan_id = "retry-plan".to_string();

        store
            .record_recipe_attempt("cook", 2, "run-2", &retry_plan)
            .unwrap();
        store
            .record_recipe_attempt("cook", 2, "run-2", &retry_plan)
            .unwrap();

        let persisted = store.load_recipe("cook").unwrap();
        assert_eq!(persisted.attempts.len(), 2);
        assert_eq!(persisted.attempts[1].run_id, "run-2");
        let resumed = reconstruct_options(&persisted).unwrap();
        assert_eq!(store.persist_initial_recipe(&resumed).unwrap(), persisted);
        assert!(store
            .enqueue_terminal_continuation("cook", "run-2")
            .unwrap());

        let mut conflicting = retry_plan;
        conflicting.plan_id = "different".to_string();
        assert!(store
            .record_recipe_attempt("cook", 2, "run-2", &conflicting)
            .is_err());
    }

    #[test]
    fn initial_admission_reuses_a_recipe_that_captured_base_during_a_peer_admission() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let options = reconstruct_options(&recipe()).expect("canonical options");
        store
            .persist_initial_recipe(&options)
            .expect("persist initial recipe");

        let mut captured = store.load_recipe("cook").expect("load initial recipe");
        captured.finalization["task_base_sha"] = Value::String("captured-base".to_string());
        store
            .persist_recipe(&captured)
            .expect("persist captured base");

        let materialization = store
            .persist_initial_recipe_with_outcome(&options)
            .expect("peer admission adopts captured base");
        assert!(!materialization.created);
        assert_eq!(materialization.recipe, captured);
        assert_eq!(materialization.recipe.attempts.len(), 1);
    }

    #[test]
    fn recipe_correction_transitions_from_pre_provider_supersede_to_frozen_boundaries() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let mut original = reconstruct_options(&recipe()).expect("canonical options");
            original.identity.initial_run_id = "run-1".to_string();
            persist_initial_recipe(&original).expect("persist original recipe");
            crate::agent_task_lifecycle::submit_plan(
                &original.identity.initial_plan,
                Some("run-1"),
            )
            .expect("materialize pre-provider attempt");
            crate::agent_task_lifecycle::record_pre_execution_failure(
                "run-1",
                &original.identity.initial_plan,
                "provider_missing",
                &Error::internal_unexpected("provider executable is unavailable"),
            )
            .expect("record pre-provider failure");

            let mut corrected = original.clone();
            corrected.identity.initial_run_id = "run-2".to_string();
            corrected.workspace.to_worktree = "corrected-target".to_string();
            corrected.finalization.title = "Corrected Cook".to_string();
            let superseded =
                persist_initial_recipe(&corrected).expect("supersede pre-provider recipe");
            assert_eq!(superseded.attempts.len(), 2);
            assert_eq!(superseded.attempts[0].run_id, "run-1");
            assert_eq!(superseded.attempts[1].run_id, "run-2");
            let history = CookRecipeStore::from_current_data_root()
                .unwrap()
                .recipe_path("cook")
                .parent()
                .unwrap()
                .join("recipe-history");
            let archived: AgentTaskCookRecipe = serde_json::from_slice(
                &fs::read(history.join("0001.recipe.json")).expect("immutable recipe history"),
            )
            .expect("parse archived recipe");
            assert_eq!(archived.attempts[0].run_id, "run-1");
            let diff: Value = serde_json::from_slice(
                &fs::read(history.join("0001.supersession.json")).expect("supersession diff"),
            )
            .expect("parse supersession diff");
            assert_eq!(diff["replacement_attempt_run_id"], "run-2");
            assert!(diff["changed_fields"]
                .as_array()
                .expect("changed fields")
                .iter()
                .any(|field| field == "finalization.to_worktree"));

            crate::agent_task_lifecycle::submit_plan(
                &corrected.identity.initial_plan,
                Some("run-2"),
            )
            .expect("materialize provider attempt");
            crate::agent_task_lifecycle::rewrite_record_for_test("run-2", |record| {
                record.set_provider_execution_for_test(
                    crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                );
            })
            .expect("record provider execution");
            let existing = load_recipe("cook").expect("load corrected recipe");
            let mut source_corrected = existing.clone();
            source_corrected.source_refs = vec!["corrected-source".to_string()];
            let error = ensure_correction_is_safe_in_store(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                &existing,
                &source_corrected,
                &recipe_mismatch_fields(&existing, &source_corrected),
            )
            .expect_err("authenticated candidate freezes source inputs");
            assert!(error.message.contains("candidate execution"));
            assert!(error.message.contains("source_refs"));

            crate::agent_task_lifecycle::rewrite_record_for_test("run-2", |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion",
                    promotion_value("applied", serde_json::json!([])),
                );
            })
            .expect("record applied promotion");
            let mut destination_corrected = existing.clone();
            destination_corrected.finalization["to_worktree"] = serde_json::json!("other-target");
            let error = ensure_correction_is_safe_in_store(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                &existing,
                &destination_corrected,
                &recipe_mismatch_fields(&existing, &destination_corrected),
            )
            .expect_err("applied promotion freezes destination inputs");
            assert!(error.message.contains("promotion execution"));
            assert!(error.message.contains("finalization.to_worktree"));

            crate::agent_task_lifecycle::rewrite_record_for_test("run-2", |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion/gate_results",
                    serde_json::json!([]),
                );
            })
            .expect("record empty gate projection");
            let mut gate_corrected = existing.clone();
            gate_corrected.gate_policy["verify"] = serde_json::json!(["corrected gate"]);
            ensure_correction_is_safe_in_store(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                &existing,
                &gate_corrected,
                &recipe_mismatch_fields(&existing, &gate_corrected),
            )
            .expect("empty gate arrays do not freeze gate policy");
            crate::agent_task_lifecycle::rewrite_record_for_test("run-2", |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion/deterministic_gates",
                    serde_json::json!([
                        { "id": "gate", "status": "succeeded", "command": [], "exit_code": 0 }
                    ]),
                );
            })
            .expect("record gate execution");
            let error = ensure_correction_is_safe_in_store(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                &existing,
                &gate_corrected,
                &recipe_mismatch_fields(&existing, &gate_corrected),
            )
            .expect_err("executed gates freeze gate policy");
            assert!(error.message.contains("gate execution"));
            assert!(error.message.contains("gate_policy"));

            crate::agent_task_lifecycle::rewrite_record_for_test("run-2", |record| {
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/finalization",
                    serde_json::json!({ "status": "review_ready" }),
                );
            })
            .expect("record finalization");
            let mut finalization_corrected = existing;
            finalization_corrected.finalization["title"] = serde_json::json!("Different title");
            let error = ensure_correction_is_safe_in_store(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                &load_recipe("cook").expect("load finalized recipe"),
                &finalization_corrected,
                &recipe_mismatch_fields(
                    &load_recipe("cook").expect("load finalized recipe"),
                    &finalization_corrected,
                ),
            )
            .expect_err("finalization freezes finalization policy");
            assert!(error.message.contains("finalization execution"));
            assert!(error.message.contains("finalization"));
        });
    }

    #[test]
    fn rooted_recipe_validation_uses_its_own_lifecycle_store() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let (store, lifecycle_store) = rooted_stores(&context);
            let original = recipe();
            store.persist_recipe(&original).expect("persist recipe");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &lifecycle_store,
                &original.attempts[0].plan,
                Some("run"),
            )
            .expect("materialize provider attempt");
            {
                let _config = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
                    lifecycle_store.roots().config(),
                );
                let _data = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
                    lifecycle_store.roots().data(),
                );
                crate::agent_task_lifecycle::rewrite_record_for_test("run", |record| {
                    record.set_provider_execution_for_test(
                        crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                    );
                })
            }
            .expect("record provider execution");

            let mut corrected = reconstruct_options(&original).expect("reconstruct options");
            corrected
                .workspace
                .source_refs
                .push("corrected-source".to_string());

            assert!(
                store.persist_initial_recipe(&corrected).is_err(),
                "the recipe-rooted check must see the provider execution outside the ambient home"
            );
        });
    }

    #[test]
    fn supersession_intent_recovers_before_and_after_active_recipe_replacement() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = CookRecipeStore::new(context.path_roots());
        let previous = recipe();
        let mut replacement = previous.clone();
        replacement.finalization["title"] = serde_json::json!("corrected");
        replacement.attempts.push(AgentTaskCookRecipeAttempt {
            lineage: None,
            attempt: 2,
            run_id: "run-2".to_string(),
            plan: previous.attempts[0].plan.clone(),
        });
        let supersession = AgentTaskCookRecipeSupersession {
            schema: SUPERSESSION_SCHEMA.to_string(),
            previous: previous.clone(),
            replacement: replacement.clone(),
            changed_fields: vec!["finalization".to_string()],
        };

        store
            .persist_recipe(&previous)
            .expect("persist previous recipe");
        write_supersession(&store, &supersession)
            .expect("persist intent before active replacement");
        recover_pending_supersession(&store, "cook").expect("recover interrupted replacement");
        assert_eq!(store.load_recipe("cook").unwrap(), replacement);
        assert!(!store.supersession_path("cook").exists());

        store
            .persist_recipe(&previous)
            .expect("reset active recipe");
        write_supersession(&store, &supersession).expect("persist retry intent");
        store
            .persist_recipe(&replacement)
            .expect("simulate interruption after active replacement");
        recover_pending_supersession(&store, "cook").expect("idempotently finish archived history");
        assert_eq!(store.load_recipe("cook").unwrap(), replacement);
        assert!(!store.supersession_path("cook").exists());
        assert_eq!(
            serde_json::from_slice::<AgentTaskCookRecipe>(
                &fs::read(
                    store
                        .recipe_path("cook")
                        .parent()
                        .unwrap()
                        .join("recipe-history/0001.recipe.json"),
                )
                .unwrap(),
            )
            .unwrap(),
            previous
        );
    }

    /// Rooted in explicit stores rather than a mutated process environment
    /// (#7505). This assertion is an absence — a non-applied promotion leaves
    /// destination inputs correctable — so it is only meaningful if the freeze
    /// check actually observes the promotion recorded here. The write and the
    /// read therefore name the *same* lifecycle store: a rooted spelling that
    /// split them would satisfy the `expect` by never seeing the promotion at
    /// all, which is the false pass this test has to avoid.
    #[test]
    fn non_applied_promotion_reports_do_not_freeze_destination_inputs() {
        let recipe_context = homeboy_core::test_support::HermeticTestContext::new();
        let recipe_store = CookRecipeStore::new(recipe_context.path_roots());
        let lifecycle_store =
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(recipe_context.path_roots());

        let recipe = recipe();
        recipe_store
            .persist_recipe(&recipe)
            .expect("persist recipe");
        crate::agent_task_lifecycle::submit_plan_in_store(
            &lifecycle_store,
            &recipe.attempts[0].plan,
            Some("run"),
        )
        .expect("materialize attempt");
        let mut corrected = recipe.clone();
        corrected.finalization["to_worktree"] = serde_json::json!("other-target");
        for status in ["dry_run", "no_changes", "no_changes_gate_failed"] {
            homeboy_core::test_support::with_isolated_home(|_| {
                let _config = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
                    lifecycle_store.roots().config(),
                );
                let _data = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
                    lifecycle_store.roots().data(),
                );
                crate::agent_task_lifecycle::rewrite_record_for_test("run", |record| {
                    crate::agent_task_service::set_cook_delivery_artifact_for_test(
                        record.cook_delivery_for_test(),
                        "/promotion",
                        promotion_value(status, serde_json::json!([])),
                    );
                })
            })
            .expect("record non-applied promotion");
            // Same store the promotion was just written to. If this read used a
            // different home the loop would pass without ever seeing it.
            ensure_correction_is_safe_in_store(
                &lifecycle_store,
                &recipe,
                &corrected,
                &recipe_mismatch_fields(&recipe, &corrected),
            )
            .expect("non-applied promotion leaves destination correctable");
        }
    }

    #[test]
    fn malformed_recipe_is_reported_by_status_without_executing_work() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let (store, lifecycle_store) = rooted_stores(&context);
        let (_, plan) = persist_recipe_run(&store, &lifecycle_store);
        let aggregate = succeeded_aggregate(&plan);
        crate::agent_task_lifecycle::record_run_aggregate_in_store(
            &lifecycle_store,
            "run",
            &plan,
            &aggregate,
        )
        .unwrap();
        fs::write(store.recipe_path("cook"), b"not json").unwrap();

        let record = crate::agent_task_lifecycle::reconcile_status_in_store(
            &lifecycle_store,
            "run",
            crate::agent_task_lifecycle::AgentTaskStatusOptions::default(),
            false,
        )
        .unwrap()
        .record;

        assert!(matches!(
            record.cook_continuation().and_then(|c| c.scheduler.as_ref()),
            Some(CookContinuationScheduler::Failed { message, .. })
                if message.contains("malformed durable cook recipe")
        ));
        assert!(claim_next_from(&store).is_err());
    }
}

/// One controller drives a Cook at a time (#15566).
#[cfg(test)]
mod cook_driver_tests {
    use super::CookRecipeStore;
    use fs4::fs_std::FileExt;
    use std::fs::OpenOptions;

    /// A lock held through a separate open file stands in for another
    /// process: advisory locks conflict per open file description.
    fn hold_as_other_process(store: &CookRecipeStore, cook_id: &str) -> std::fs::File {
        let path = store.driver_lock_path(cook_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "4242").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(file.try_lock_exclusive().unwrap());
        file
    }

    #[test]
    fn a_cook_driven_elsewhere_cannot_be_driven_here() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let other = hold_as_other_process(&store, "cook");

        assert!(store.try_acquire_cook_driver("cook").unwrap().is_none());
        assert_eq!(
            store.foreign_cook_driver("cook").unwrap().as_deref(),
            Some("4242")
        );
        // Distinct Cooks are driven independently.
        assert!(store.try_acquire_cook_driver("cook-b").unwrap().is_some());

        // Concurrent process-spawning tests can briefly inherit this open
        // description across fork; release the fixture lock explicitly.
        FileExt::unlock(&other).unwrap();
        drop(other);
        assert!(store.foreign_cook_driver("cook").unwrap().is_none());
        assert!(store.try_acquire_cook_driver("cook").unwrap().is_some());
    }

    #[test]
    fn driving_is_reentrant_within_a_process_and_released_on_last_drop() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());

        let outer = store.try_acquire_cook_driver("cook").unwrap().unwrap();
        let inner = store.try_acquire_cook_driver("cook").unwrap().unwrap();
        // This process is the driver, so it is not foreign to itself.
        assert!(store.foreign_cook_driver("cook").unwrap().is_none());

        let path = store.driver_lock_path("cook");
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(
            !probe.try_lock_exclusive().unwrap(),
            "still held after one acquisition"
        );

        drop(inner);
        assert!(
            !probe.try_lock_exclusive().unwrap(),
            "held until the last guard drops"
        );
        drop(outer);
        assert!(
            probe.try_lock_exclusive().unwrap(),
            "released after the last guard"
        );
    }

    /// A subprocess forked by any other thread inherits the driver lock's open
    /// file description until it execs. Releasing the last guard must still
    /// release the Cook immediately, not when that unrelated child gets around
    /// to exec (the load-dependent failure of the reentrancy test above).
    #[test]
    fn last_drop_releases_the_cook_even_while_a_forked_child_shares_the_lock() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let driver = store.try_acquire_cook_driver("cook").unwrap().unwrap();

        let path = store.driver_lock_path("cook");
        // `try_clone` dups the descriptor: the same open file description a
        // fork-inherited descriptor refers to.
        let inherited = super::held_cook_drivers()
            .lock()
            .unwrap()
            .get(&path)
            .expect("held driver lock")
            .2
            .try_clone()
            .unwrap();
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(!probe.try_lock_exclusive().unwrap(), "held while driving");

        drop(driver);
        assert!(
            probe.try_lock_exclusive().unwrap(),
            "released on last drop despite a shared descriptor"
        );
        drop(inherited);
    }

    /// Daemon jobs run as threads, so another thread is another controller.
    #[test]
    fn another_thread_in_this_process_is_another_controller() {
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let _driver = store.try_acquire_cook_driver("cook").unwrap().unwrap();

        let other = store.clone();
        let (acquired, foreign) = std::thread::spawn(move || {
            (
                other.try_acquire_cook_driver("cook").unwrap().is_some(),
                other.foreign_cook_driver("cook").unwrap(),
            )
        })
        .join()
        .unwrap();
        assert!(!acquired);
        assert_eq!(foreign, Some(std::process::id().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn process_driver_probe() {
        let Some(root) = std::env::var_os("HOMEBOY_TEST_DRIVER_ROOT") else {
            return;
        };
        let store = CookRecipeStore::from_data_root(root.into());
        let _driver = store
            .try_acquire_cook_driver("process-cook")
            .unwrap()
            .unwrap();
        std::fs::write(store.data_root().join("driver-ready"), b"ready").unwrap();
        loop {
            std::thread::park();
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_death_releases_ownership_without_expiry_or_record_repair() {
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let store = CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let mut child = Child(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agent_task_service::cook_recipe::cook_driver_tests::process_driver_probe",
                    "--nocapture",
                ])
                .env("HOMEBOY_TEST_DRIVER_ROOT", temp.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !temp.path().join("driver-ready").exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "driver child exited before readiness"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "driver child readiness deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(store
            .try_acquire_cook_driver("process-cook")
            .unwrap()
            .is_none());
        assert!(store.foreign_cook_driver("process-cook").unwrap().is_some());
        let pid_record = std::fs::read(store.driver_lock_path("process-cook")).unwrap();
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert_eq!(
            std::fs::read(store.driver_lock_path("process-cook")).unwrap(),
            pid_record
        );
        assert!(store.foreign_cook_driver("process-cook").unwrap().is_none());
        assert!(store
            .try_acquire_cook_driver("process-cook")
            .unwrap()
            .is_some());
    }
}
