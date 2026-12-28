//! Runner exec-driver hook.
//!
//! The daemon's `/exec` endpoint runs a runner job as a local child process:
//! it prepares a process plan (resolving the runner, cwd, command, and secret
//! environment) and then executes that child with the daemon's job callbacks
//! (cancellation, progress, child-identity acknowledgement, output capture).
//!
//! That prepare+execute path is the ONLY runner-specific behavior left in the
//! otherwise-general daemon (which also serves health, lifecycle, file, and
//! code-analysis job endpoints). It is inverted behind this driver trait so the
//! daemon stays in `homeboy-core` while the optional runner crate supplies the
//! process-execution implementation.
//!
//! With no driver registered (single-machine install with no runner) the
//! [`NoopRunnerExecDriver`] errors clearly — the `/exec` endpoint is only
//! reached when a runner job was actually dispatched.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::error::{Error, Result};
use crate::runner_job_execution_context::RunnerJobExecutionContext;
use crate::server::HeartbeatOnlyStallPolicy;
use crate::source_snapshot::SourceSnapshot;
use homeboy_runner_contract::{
    RunnerExecutionEnvelope, RunnerResourceGuardLimits, RunnerResourceMetrics,
};
use uuid::Uuid;

/// Everything the driver needs to build a runner process plan. Mirrors the
/// daemon's `ExecRequest`, but carries the runner descriptor as raw JSON so no
/// runner type crosses the core boundary.
pub struct RunnerExecPrepareRequest {
    pub runner_id: String,
    /// The optional inline runner descriptor from the exec request body,
    /// deserialized by the driver on the runner side.
    pub runner: Option<Value>,
    pub project_id: Option<String>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub env: HashMap<String, String>,
    pub secret_env_names: Vec<String>,
    /// The already-computed secret-env plan, serialized. `None` when default.
    pub secret_env_plan: Option<Value>,
    pub capture_patch: bool,
    pub raw_exec: bool,
    pub source_snapshot: Option<SourceSnapshot>,
    pub require_paths: Vec<String>,
    /// Ordered installed extension IDs whose runner-local scripts contribute env.
    pub extension_env_providers: Vec<String>,
    /// Canonical durable run identity resolved by the daemon from the explicit
    /// idempotency key or its compatible lifecycle/metadata fallback.
    pub authoritative_run_id: Option<String>,
    pub validate_require_paths_on_host: bool,
}

/// A prepared runner process, slimmed to the fields the daemon reads while it
/// drives the child. The runner descriptor itself stays inside the driver.
#[derive(Debug, Clone)]
pub struct PreparedDaemonExec {
    pub runner_id: String,
    pub cwd: String,
    pub command: Vec<String>,
    pub env: HashMap<String, String>,
    pub secret_env_names: Vec<String>,
    pub source_snapshot: SourceSnapshot,
    pub require_paths: Vec<String>,
    /// The runner's declared process capacity. The daemon uses this to admit a
    /// local child before creating its bounded pre-spawn reservation.
    pub concurrency_limit: Option<usize>,
    pub heartbeat_only_stall: HeartbeatOnlyStallPolicy,
    /// Non-secret provider identity and emitted key provenance for durable output.
    pub extension_env_provenance: Value,
    /// The job artifact directory the child's output and exit record go to,
    /// set by the daemon once it holds the job's custody (#16681). A driver
    /// spawns the child there so it survives a daemon restart.
    pub output_dir: Option<std::path::PathBuf>,
    pub job_cgroup: Option<Arc<crate::job_cgroup::JobCgroup>>,
    /// Opaque driver-owned plan handle carried back into `execute`. The daemon
    /// never inspects it; it exists so the driver can reconstruct the full
    /// runner process without re-preparing.
    plan_token: Arc<dyn std::any::Any + Send + Sync>,
}

/// The daemon-visible process plan prepared by a runner-specific driver.
pub struct PreparedDaemonExecRequest {
    pub runner_id: String,
    pub cwd: String,
    pub command: Vec<String>,
    pub env: HashMap<String, String>,
    pub secret_env_names: Vec<String>,
    pub source_snapshot: SourceSnapshot,
    pub require_paths: Vec<String>,
    pub concurrency_limit: Option<usize>,
    pub heartbeat_only_stall: HeartbeatOnlyStallPolicy,
    pub extension_env_provenance: Value,
    pub plan_token: Arc<dyn std::any::Any + Send + Sync>,
}

impl PreparedDaemonExec {
    /// Construct a prepared exec. `plan_token` is the driver's private full
    /// plan; the daemon-visible fields are the process descriptor.
    pub fn new(request: PreparedDaemonExecRequest) -> Self {
        let PreparedDaemonExecRequest {
            runner_id,
            cwd,
            command,
            env,
            secret_env_names,
            source_snapshot,
            require_paths,
            concurrency_limit,
            heartbeat_only_stall,
            extension_env_provenance,
            plan_token,
        } = request;
        Self {
            runner_id,
            cwd,
            command,
            env,
            secret_env_names,
            source_snapshot,
            require_paths,
            concurrency_limit,
            heartbeat_only_stall,
            extension_env_provenance,
            output_dir: None,
            job_cgroup: None,
            plan_token,
        }
    }

    /// The driver-owned opaque plan handle.
    pub fn plan_token(&self) -> &Arc<dyn std::any::Any + Send + Sync> {
        &self.plan_token
    }
}

/// The output of running a runner child, slimmed to what the daemon serializes.
#[derive(Debug, Clone, Default)]
pub struct DaemonExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub extension_env_provenance: Value,
    /// Non-secret runner diagnostics persisted with the terminal result.
    pub diagnostic_hints: Vec<String>,
    /// Serialized `RunnerResourceMetrics`, if any.
    pub metrics: Option<Value>,
    /// Serialized command-capture metadata, if any.
    pub capture: Option<Value>,
}

/// A cancellation probe the driver polls while the child runs.
pub type ExecCancellationProbe = Box<dyn FnMut() -> bool + Send>;
/// A progress sink the driver invokes with structured progress events.
pub type ExecProgressSink = Arc<dyn Fn(Value) -> Result<()> + Send + Sync + 'static>;
/// Identity of a spawned runner workload root, captured when it was spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerChildIdentity {
    pub pid: u32,
    pub process_group_id: Option<u32>,
    pub start_identity: Option<crate::process::ProcessStartIdentity>,
}

impl RunnerChildIdentity {
    pub(super) fn capture(pid: u32, process_group_id: Option<u32>) -> Self {
        Self {
            pid,
            process_group_id,
            start_identity: crate::process::process_start_identity(pid).ok().flatten(),
        }
    }

    pub(super) fn starttime_ticks(&self) -> Option<u64> {
        match self.start_identity {
            Some(crate::process::ProcessStartIdentity::Linux { starttime_ticks }) => {
                Some(starttime_ticks)
            }
            _ => None,
        }
    }
}

impl From<crate::engine::command::ExecutionIdentity> for RunnerChildIdentity {
    fn from(identity: crate::engine::command::ExecutionIdentity) -> Self {
        #[cfg(target_os = "linux")]
        return Self {
            pid: identity.root_pid,
            process_group_id: identity.root_pgid,
            // The supervisor captured the ticks before it could reap the root.
            start_identity: identity.starttime_ticks().map(|starttime_ticks| {
                crate::process::ProcessStartIdentity::Linux { starttime_ticks }
            }),
        };
        #[cfg(not(target_os = "linux"))]
        Self::capture(identity.root_pid, identity.root_pgid)
    }
}

/// A child-started acknowledgement callback invoked with the workload root's
/// identity as captured by its execution owner at spawn.
pub type ExecChildStarted = Arc<dyn Fn(RunnerChildIdentity) -> Result<()> + Send + Sync + 'static>;

/// Poll a job's existing output under custody. Pass `true` for the final drain.
pub type ExecOutputPoll = Box<dyn FnMut(bool) + Send>;

/// A resumed sampler observes the job; only the daemon can stop it.
pub trait AdoptedResourceGuard {
    fn violated(&self) -> bool;
    fn finish(self: Box<Self>, elapsed: Duration) -> RunnerResourceMetrics;
}

/// The runner process prepare+execute contract the daemon depends on.
pub trait RunnerExecDriver: Send + Sync {
    /// Prepare a runner process plan from the exec request.
    fn prepare(&self, request: RunnerExecPrepareRequest) -> Result<PreparedDaemonExec>;

    /// Prepare a sealed staged submission. Drivers that own staged source
    /// materialization override this so the daemon never accepts a caller-owned
    /// workspace path as execution authority.
    fn prepare_staged(
        &self,
        _request: RunnerExecPrepareRequest,
        _job_id: Uuid,
        _envelope: &RunnerExecutionEnvelope,
    ) -> Result<PreparedDaemonExec> {
        Err(Error::internal_unexpected(
            "runner exec driver does not support staged direct execution",
        ))
    }

    /// Follow output for a child already re-adopted by the daemon. This hook
    /// observes only: the daemon still owns supervision and terminalization.
    fn follow_adopted_output(
        &self,
        _dir: &Path,
        _pid: u32,
        _elapsed: Duration,
        _job_cgroup: Option<Arc<crate::job_cgroup::JobCgroup>>,
        _progress_sink: ExecProgressSink,
    ) -> Option<ExecOutputPoll> {
        None
    }

    /// Resume sampling with the job's saved limits, without reconfiguring its cgroup.
    fn resume_resource_guard(
        &self,
        _pid: u32,
        _job_cgroup: Option<Arc<crate::job_cgroup::JobCgroup>>,
        _limits: RunnerResourceGuardLimits,
    ) -> Option<Box<dyn AdoptedResourceGuard>> {
        None
    }

    /// Execute a prepared runner child, driving it with the daemon's
    /// cancellation, progress, and child-identity callbacks.
    ///
    /// The daemon may mutate `prepared.env` (e.g. to inject the child
    /// reservation id) between `prepare` and `execute`, so implementations MUST
    /// honor `prepared.env` rather than any environment captured at prepare
    /// time.
    fn execute(
        &self,
        prepared: &PreparedDaemonExec,
        execution_context: &RunnerJobExecutionContext,
        is_cancelled: ExecCancellationProbe,
        progress_sink: Option<ExecProgressSink>,
        require_child_identity_acknowledgement: bool,
        child_started: Option<ExecChildStarted>,
    ) -> Result<DaemonExecOutput>;
}

/// Default driver used when no runner layer is registered.
struct NoopRunnerExecDriver;

const NO_DRIVER: &str = "runner subsystem is unavailable: cannot execute a runner exec job";

impl RunnerExecDriver for NoopRunnerExecDriver {
    fn prepare(&self, _request: RunnerExecPrepareRequest) -> Result<PreparedDaemonExec> {
        Err(Error::internal_unexpected(NO_DRIVER))
    }

    fn execute(
        &self,
        _prepared: &PreparedDaemonExec,
        _execution_context: &RunnerJobExecutionContext,
        _is_cancelled: ExecCancellationProbe,
        _progress_sink: Option<ExecProgressSink>,
        _require_child_identity_acknowledgement: bool,
        _child_started: Option<ExecChildStarted>,
    ) -> Result<DaemonExecOutput> {
        Err(Error::internal_unexpected(NO_DRIVER))
    }
}

homeboy_engine_primitives::provider_registry_arc! {
    provider: dyn RunnerExecDriver,
    noop: NoopRunnerExecDriver,
    /// Register the runner exec driver. Called once at startup by the runner layer.
    register: pub fn register_runner_exec_driver,
    /// Resolve the active driver, cloning the `Arc` so the registry lock is not
    /// held while a (potentially long-running) child process executes.
    active: pub(super) fn active_driver,
}

/// Prepare a runner process via the registered driver (or the no-op driver).
pub(crate) fn prepare_exec(request: RunnerExecPrepareRequest) -> Result<PreparedDaemonExec> {
    active_driver().prepare(request)
}

/// Prepare a sealed staged runner process via the registered driver.
pub(crate) fn prepare_staged_exec(
    request: RunnerExecPrepareRequest,
    job_id: Uuid,
    envelope: &RunnerExecutionEnvelope,
) -> Result<PreparedDaemonExec> {
    active_driver().prepare_staged(request, job_id, envelope)
}

/// Execute a prepared runner child via the registered driver. The registry lock
/// is released before the child runs.
pub(crate) fn execute_exec(
    prepared: &PreparedDaemonExec,
    execution_context: &RunnerJobExecutionContext,
    is_cancelled: ExecCancellationProbe,
    progress_sink: Option<ExecProgressSink>,
    require_child_identity_acknowledgement: bool,
    child_started: Option<ExecChildStarted>,
) -> Result<DaemonExecOutput> {
    let timing_store = crate::observation::ObservationStore::open_initialized()
        .map_err(|error| {
            crate::log_status!("observe", "phase timing persistence failed: {}", error);
        })
        .ok();
    let identity = execution_context.assertion();
    let _execution = timing_store.as_ref().map(|store| {
        store
            .phase_timer(&identity.controller_run_id)
            .into_guard("runner.execution")
    });
    active_driver().execute(
        prepared,
        execution_context,
        is_cancelled,
        progress_sink,
        require_child_identity_acknowledgement,
        child_started,
    )
}
