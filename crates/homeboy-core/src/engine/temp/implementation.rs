//! Runtime-temp implementation behind the stable `engine::temp` facade.

use crate::error::{Error, Result};
use crate::paths;
use homeboy_engine_primitives::fs_index_lock::{FsIndexLock, FsIndexLockConfig};
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

mod contract {
    use super::*;

    pub(super) const RUNTIME_TEMP_PIN_FILE: &str = ".homeboy-runtime-temp-pin-v1";
    pub(super) const RUNTIME_TEMP_PIN_SCHEMA_LINE: &str = "schema=homeboy-runtime-temp-pin-v1";
    pub(super) const RUN_OWNER_FILE: &str = ".homeboy-run-owner-v1.json";
    pub(super) const RUN_OWNER_SCHEMA: &str = "homeboy/runtime-run-owner/v1";
    pub(super) const CLEANUP_LOCK_DIR: &str = ".cleanup.lock";
    /// Lease a live cleanup owner renews on every heartbeat.
    ///
    /// This bounds only the case where the owner's process identity cannot be
    /// disproved. An owner whose recorded identity has demonstrably exited is
    /// reclaimed without waiting this out — see `acquire_cleanup_lock_with_policy`.
    pub(super) const CLEANUP_LOCK_STALE_AFTER: Duration = Duration::from_secs(300);
    /// Contention tolerance for a *live* holder: ~2s of retries.
    ///
    /// Deliberately far shorter than [`CLEANUP_LOCK_STALE_AFTER`]. Waiting out a
    /// 300s lease inside one acquisition would turn a busy lock into a 300s
    /// hang, and it is unnecessary: reclaim is driven by process identity, not
    /// by the lease, so an abandoned lock is recovered on the first attempt
    /// rather than after the lease expires.
    pub(super) const CLEANUP_LOCK_ATTEMPTS: usize = 100;
    pub(super) const CLEANUP_LOCK_SLEEP: Duration = Duration::from_millis(20);
    pub(super) const CLEANUP_LOCK_OWNER_FILE: &str = "owner.json";
    pub(super) const ALLOCATION_STAGING_PREFIX: &str = ".homeboy-runtime-temp-allocating-";
    pub(super) const CORRUPT_OWNER_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
}
use contract::*;

const RUN_OWNER_LOCK: FsIndexLockConfig = FsIndexLockConfig {
    name: ".owner.lock",
    stale_after: Duration::from_secs(30),
    attempts: 100,
    sleep: Duration::from_millis(20),
    subject: "runtime run owner",
};

const CLEANUP_LOCK_CLAIM: FsIndexLockConfig = FsIndexLockConfig {
    name: ".cleanup.lock.claim",
    stale_after: Duration::from_secs(30),
    attempts: 100,
    sleep: Duration::from_millis(20),
    subject: "runtime cleanup lock claim",
};

/// A process-owned pin which prevents runtime-temp cleanup from removing its directory.
#[derive(Debug)]
pub(crate) struct RuntimeTempPin {
    path: PathBuf,
}

/// A durable, process-scoped owner for temporary bytes created by a Homeboy
/// workload. Dropping the owner removes its temp tree. If removal is interrupted,
/// the terminal owner record lets the existing sweep reclaim what remains.
#[derive(Debug)]
pub struct RuntimeTempOwner {
    path: PathBuf,
    exported_path: PathBuf,
    runtime_tmp_alias: Option<PathBuf>,
    pin: Option<RuntimeTempPin>,
}

impl RuntimeTempOwner {
    /// Allocate a metadata-backed child temp root before launching a workload.
    ///
    /// The temp root is exported to the child as `TMPDIR`, so it carries the
    /// same socket-safety obligation as the invocation temp root and is
    /// allocated through the same placement logic (#14384).
    pub fn allocate(prefix: &str, producer: &str) -> Result<Self> {
        let short = crate::engine::invocation::short_invocation_id();
        let (path, pin, placement) = socket_safe_run_temp_dir(&short, prefix, Some(producer))?;
        let exported = (|| {
            let runtime_root = crate::engine::invocation::invocation_runtime_root()?;
            fs::create_dir_all(&runtime_root).map_err(|error| {
                Error::internal_io(
                    format!(
                        "Failed to create socket-safe runtime directory {}: {error}",
                        runtime_root.display()
                    ),
                    Some("runtime.tmp.alias.root".to_string()),
                )
            })?;
            crate::engine::invocation::exported_runtime_tmp_dir(
                &runtime_root,
                &short,
                &path,
                placement,
            )
        })();
        let (exported_path, runtime_tmp_alias) = match exported {
            Ok(exported) => exported,
            Err(error) => {
                drop(pin);
                let _ = fs::remove_dir_all(&path);
                return Err(error);
            }
        };
        Ok(Self {
            path,
            exported_path,
            runtime_tmp_alias,
            pin: Some(pin),
        })
    }

    /// The directory inherited by child processes as their temporary root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bind the durable run that owns this workload when one is available.
    pub fn bind_run_id(&self, run_id: &str) -> Result<()> {
        bind_run_dir_owner(&self.path, Some(run_id), None)
    }

    /// Environment variables understood by common child toolchains.
    pub fn child_env_vars(&self) -> Vec<(String, String)> {
        let path = self.exported_path.display().to_string();
        vec![
            ("TMPDIR".to_string(), path.clone()),
            ("TMP".to_string(), path.clone()),
            ("TEMP".to_string(), path),
        ]
    }

    /// Wrap a POSIX-shell workload with the durable ownership protocol on its
    /// host. This lets direct SSH execution use the same cleanup contract as
    /// local process owners without assuming its temp filesystem is mounted on
    /// the controller.
    pub fn remote_shell_command(command: &str, producer: &str, run_id: Option<&str>) -> String {
        let owner_id =
            serde_json::to_string(&uuid::Uuid::new_v4().to_string()).expect("UUID is valid JSON");
        let producer = serde_json::to_string(producer).expect("producer is valid JSON");
        let run_id = run_id
            .map(|run_id| serde_json::to_string(run_id).expect("run ID is valid JSON"))
            .unwrap_or_else(|| "null".to_string());
        let runtime_tmpdir_env = runtime_tmpdir_env();
        let data_dir_env = crate::product_identity::PRODUCT_IDENTITY.env_var("DATA_DIR");
        let product_id = crate::product_identity::PRODUCT_IDENTITY.data_dirname;
        let alias_name = format!("{}.t", crate::engine::invocation::short_invocation_id());
        let invocation_runtime_dir_env =
            crate::engine::invocation::HOMEBOY_INVOCATION_RUNTIME_DIR_ENV;

        format!(
            r#"set -eu
if [ -n "${{{runtime_tmpdir_env}:-}}" ]; then
  runtime_tmp_root="${runtime_tmpdir_env}"
elif [ -n "${{{data_dir_env}:-}}" ]; then
  runtime_tmp_root="${data_dir_env}/runtime/tmp"
elif [ -n "${{XDG_DATA_HOME:-}}" ]; then
  runtime_tmp_root="$XDG_DATA_HOME/{product_id}/runtime/tmp"
else
  runtime_tmp_root="$HOME/.local/share/{product_id}/runtime/tmp"
fi
mkdir -p "$runtime_tmp_root"
runtime_tmp_dir="$(mktemp -d "$runtime_tmp_root/homeboy-runner-tmp.XXXXXX")"
if [ -n "${{{invocation_runtime_dir_env}:-}}" ]; then
  runtime_tmp_alias_root="${invocation_runtime_dir_env}"
elif [ -d /tmp ] && [ -w /tmp ]; then
  runtime_tmp_alias_root="/tmp/hb-$(id -u)"
elif [ -n "${{XDG_RUNTIME_DIR:-}}" ]; then
  runtime_tmp_alias_root="$XDG_RUNTIME_DIR/hb"
else
  runtime_tmp_alias_root="${{TMPDIR:-$HOME/.cache}}/hb"
fi
mkdir -p "$runtime_tmp_alias_root"
runtime_tmp_alias="$runtime_tmp_alias_root/{alias_name}"
ln -s "$runtime_tmp_dir" "$runtime_tmp_alias"
runtime_tmp_owner="$runtime_tmp_dir/{RUN_OWNER_FILE}"
runtime_tmp_pin="$runtime_tmp_dir/{RUNTIME_TEMP_PIN_FILE}"
runtime_tmp_created="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
runtime_tmp_write_owner() {{
  runtime_tmp_state="$1"
  runtime_tmp_reason="$2"
  runtime_tmp_completed="$3"
  printf '{{"schema":"{RUN_OWNER_SCHEMA}","owner_id":{owner_id},"owner_pid":%s,"run_id":{run_id},"invocation_ids":[],"state":"%s","created_at":"%s","completed_at":%s,"reason":"%s","producer":{producer}}}\n' "$$" "$runtime_tmp_state" "$runtime_tmp_created" "$runtime_tmp_completed" "$runtime_tmp_reason" > "$runtime_tmp_owner"
}}
runtime_tmp_write_owner active "remote workload is running" null
printf '{RUNTIME_TEMP_PIN_SCHEMA_LINE}\nowner_pid=%s\n' "$$" > "$runtime_tmp_pin"
runtime_tmp_finish() {{
  runtime_tmp_status="$1"
  runtime_tmp_completed="\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\""
  if [ "$runtime_tmp_status" -eq 0 ]; then
    runtime_tmp_write_owner succeeded "successful teardown" "$runtime_tmp_completed"
  else
    runtime_tmp_write_owner failed "remote workload exited with status $runtime_tmp_status" "$runtime_tmp_completed"
  fi
  rm -f "$runtime_tmp_alias"
  rm -f "$runtime_tmp_pin"
  exit "$runtime_tmp_status"
}}
trap 'runtime_tmp_finish 143' HUP INT TERM
set +e
(
  export TMPDIR="$runtime_tmp_alias" TMP="$runtime_tmp_alias" TEMP="$runtime_tmp_alias"
  {command}
)
runtime_tmp_status="$?"
set -e
runtime_tmp_finish "$runtime_tmp_status""#
        )
    }
}

impl Drop for RuntimeTempOwner {
    fn drop(&mut self) {
        teardown_runtime_temp(
            &self.path,
            self.runtime_tmp_alias.as_deref(),
            self.pin.take(),
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RuntimeRunOwner {
    schema: String,
    owner_id: String,
    owner_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linux_starttime_ticks: Option<u64>,
    #[serde(default)]
    process_start_identity: Option<crate::process::ProcessStartIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    invocation_ids: Vec<String>,
    state: String,
    created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The generic Homeboy subsystem that created this managed storage.
    /// Absent on entries that record no producer; those keep the generic treatment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    producer: Option<String>,
    /// Which root this owner was allocated under, when it was not the default
    /// data-volume runtime root.
    ///
    /// Socket-safe allocations degrade to the short invocation runtime root
    /// when the data-volume path cannot satisfy the `sockaddr_un` budget
    /// (#14384). Recording that here is what lets an operator reading
    /// `cleanup` output tell a deliberate degradation from a stray directory
    /// under `/tmp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<String>,
    /// The allocation prefix this owner would have carried in its directory
    /// name.
    ///
    /// A socket-safe owner's directory is named for its short id alone, because
    /// a `<prefix>-<uuid>-<nanos>` name cannot fit the `sockaddr_un` budget
    /// (#14384). `cleanup --prefix` is an operator affordance that predates
    /// that, so the prefix is recorded here and the filter honors it. Absent on
    /// entries whose name already carries the prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allocation_prefix: Option<String>,
    /// Present on agent scratch allocations (`homeboy scratch`), which no
    /// process holds: the lease alone decides how long they are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scratch: Option<scratch::ScratchLease>,
}

/// Where a socket-safe managed temp owner was allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempPlacement {
    /// The default: the data-volume runtime root, per #11125.
    DataRoot,
    /// The host's runtime temp root, named by the process that isolated this
    /// one, chosen because this process's own data root is over budget. The
    /// host's retention owns these entries like any other in that root.
    HostRuntimeRoot,
    /// The short invocation runtime root, the last resort because it usually
    /// sits on a memory-backed `/tmp`.
    InvocationRuntimeRoot,
}

impl TempPlacement {
    fn owner_value(self) -> Option<String> {
        match self {
            // Absent means "the default", which keeps every pre-existing owner
            // record valid without a migration.
            Self::DataRoot => None,
            Self::HostRuntimeRoot => Some("host-runtime-root".to_string()),
            Self::InvocationRuntimeRoot => Some("invocation-runtime-root".to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RuntimeTempCleanupOptions<'a> {
    pub apply: bool,
    pub older_than_days: u64,
    /// Optional narrower age floor for metadata-backed entries. Unmanaged
    /// entries always retain `older_than_days` because their liveness is unknown.
    pub managed_older_than_days: Option<u64>,
    pub prefix: Option<&'a str>,
    /// Reclaim candidates one pass may plan. Retained and protected entries
    /// the walk passes to reach them do not count against it.
    pub limit: usize,
    pub run_max_bytes: u64,
    pub run_max_count: usize,
    pub cursor: Option<&'a str>,
    /// Wall-clock budget for this sweep. When it is spent the sweep stops at an
    /// entry boundary and returns what it already reclaimed, with `has_more`
    /// and a resumable `next_cursor`.
    ///
    /// Without it, a caller that imposes its own deadline — the aggregate
    /// `cleanup` per-category wall — can only *kill* the sweep. That discards
    /// every reclaimed byte and, because a killed process runs no destructor,
    /// abandons the cleanup lock directory on every run (#14221).
    pub deadline: Option<Instant>,
}

impl RuntimeTempCleanupOptions<'_> {
    fn budget_spent(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

#[derive(Debug)]
struct ManagedRunInspection {
    path: PathBuf,
    name: String,
    owner: RuntimeRunOwner,
    age_seconds: u64,
    size_bytes: u64,
    allocated_bytes: u64,
    protection_reason: Option<String>,
    metadata_warning: Option<String>,
}

#[derive(Debug)]
struct RuntimeTempCleanupLock {
    path: PathBuf,
    token: String,
    /// The owner record still to be published because the filesystem was full.
    /// Until then nothing is locked and nothing has been deleted; see
    /// [`inode_free_lock`].
    pending: RefCell<Option<RuntimeTempCleanupLockOwner>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RuntimeTempCleanupLockOwner {
    #[serde(default)]
    schema: String,
    token: String,
    pid: u32,
    linux_starttime_ticks: Option<u64>,
    #[serde(default)]
    process_start_identity: Option<crate::process::ProcessStartIdentity>,
    #[serde(default)]
    operation: String,
    #[serde(default)]
    acquired_unix_ms: u64,
    heartbeat_unix_ms: u64,
    #[serde(default)]
    lease_deadline_unix_ms: u64,
    #[serde(default)]
    progress: u64,
}

impl RuntimeTempCleanupLockOwner {
    fn renew_lease(&mut self) {
        self.heartbeat_unix_ms = unix_time_ms();
        self.lease_deadline_unix_ms = self
            .heartbeat_unix_ms
            .saturating_add(CLEANUP_LOCK_STALE_AFTER.as_millis() as u64);
    }
}

impl Drop for RuntimeTempCleanupLock {
    fn drop(&mut self) {
        if self.pending.get_mut().is_some() {
            return;
        }
        let Some(root) = self.path.parent() else {
            return;
        };
        // The claim guards against a concurrent reclaim, which a live owner is
        // not subject to. Keeping the lock because the claim cannot be created
        // would block every later pass for as long as this process lives.
        let _claim = match claim_cleanup_lock(root) {
            Ok(claim) => Some(claim),
            Err(error) if error.is_storage_exhausted() => None,
            Err(_) => return,
        };
        let owner_path = self.path.join(CLEANUP_LOCK_OWNER_FILE);
        let owned = fs::read_to_string(&owner_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RuntimeTempCleanupLockOwner>(&raw).ok())
            .is_some_and(|owner| owner.token == self.token);
        if owned {
            let _ = fs::remove_file(owner_path);
            let _ = fs::remove_dir(&self.path);
        }
    }
}

impl RuntimeTempCleanupLock {
    /// Remove one entry the sweep decided to delete, taking the lock with it if
    /// the filesystem was too full to take it up front.
    fn remove_entry(
        &self,
        path: &Path,
        metadata: &fs::Metadata,
        remover: RuntimeTempEntryRemover,
    ) -> std::io::Result<()> {
        let mut pending = self.pending.borrow_mut();
        let Some(owner) = pending.as_mut() else {
            return remover(path, metadata);
        };
        owner.renew_lease();
        if inode_free_lock::remove_entry_as_lock(&self.path, path, metadata, owner)? {
            *pending = None;
        }
        Ok(())
    }

    fn heartbeat(&self) -> Result<()> {
        if self.pending.borrow().is_some() {
            return Ok(());
        }
        let owner_path = self.path.join(CLEANUP_LOCK_OWNER_FILE);
        let mut owner: RuntimeTempCleanupLockOwner =
            serde_json::from_slice(&fs::read(&owner_path).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("read runtime cleanup lock".to_string()),
                )
            })?)
            .map_err(|error| {
                Error::internal_json(error.to_string(), Some("runtime cleanup lock".to_string()))
            })?;
        if owner.token != self.token {
            return Err(Error::internal_unexpected(
                "runtime cleanup lock ownership changed during cleanup",
            ));
        }
        owner.renew_lease();
        owner.progress = owner.progress.saturating_add(1);
        match write_cleanup_lock_owner(&owner_path, &owner) {
            Err(error) if error.is_storage_exhausted() => {
                let raw = serde_json::to_vec(&owner)
                    .map_err(|error| Error::from_json_error(&error, None))?;
                inode_free_lock::renew_owner_in_place(&self.path, &raw).map_err(|error| {
                    Error::from_io_error(&error, Some("renew runtime cleanup lock".to_string()))
                })
            }
            result => result,
        }
    }
}

impl Drop for RuntimeTempPin {
    fn drop(&mut self) {
        // Pins only control cleanup eligibility. Their directories remain subject to
        // the existing retention policy after the last owner releases the pin.
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn pin_runtime_temp_dir(dir: &Path) -> Result<RuntimeTempPin> {
    let metadata = fs::symlink_metadata(dir).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("inspect runtime temp directory {}", dir.display())),
        )
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::validation_invalid_argument(
            "runtimeTempDir",
            format!(
                "Runtime temp pin requires a real directory: {}",
                dir.display()
            ),
            None,
            None,
        ));
    }

    let path = dir.join(RUNTIME_TEMP_PIN_FILE);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create runtime temp pin {}", path.display())),
            )
        })?;
    let record = format!(
        "{RUNTIME_TEMP_PIN_SCHEMA_LINE}\nowner_pid={}\n",
        std::process::id()
    );
    if let Err(error) = std::io::Write::write_all(&mut file, record.as_bytes()) {
        let _ = fs::remove_file(&path);
        return Err(Error::internal_io(
            error.to_string(),
            Some(format!("write runtime temp pin {}", path.display())),
        ));
    }

    Ok(RuntimeTempPin { path })
}

pub(crate) fn managed_run_temp_dir(prefix: &str) -> Result<(PathBuf, RuntimeTempPin)> {
    managed_run_temp_dir_for_producer(prefix, None)
}

/// Create a managed runtime-temp directory for a named generic producer.
///
/// The owner record is deliberately written at allocation time, before a
/// workload can inherit the path. This makes child-created bytes attributable
/// even if the producer is interrupted before it can write any result data.
pub(crate) fn managed_run_temp_dir_for_producer(
    prefix: &str,
    producer: Option<&str>,
) -> Result<(PathBuf, RuntimeTempPin)> {
    let root = ensure_runtime_tmp_dir()?;
    managed_run_temp_dir_in_root(
        &root,
        &unique_name(prefix, ""),
        prefix,
        producer,
        TempPlacement::DataRoot,
    )
}

/// Allocate a metadata-backed temp owner whose path a workload can safely
/// `realpath()` and then bind a UNIX socket under.
///
/// The default `<prefix>-<uuid>-<nanos>` name is ~74 bytes, which no data root
/// is short enough to absorb: the Linux budget for the whole path is 75 bytes.
/// A workload that canonicalizes `$TMPDIR` — standard practice before creating
/// sockets or doing containment proofs — therefore got a path that could not
/// hold a socket, even though the short `.t` alias it was handed could
/// (#14384).
///
/// So the directory name here is just the caller's short id. The uuid and the
/// creation time are not lost: they live in `owner.json` as `owner_id` and
/// `created_at`, which is already where cleanup reads an entry's age from.
///
/// When even the short name cannot fit under the data root — a long `$HOME` or
/// `HOMEBOY_DATA_DIR` — the owner is allocated under another root and the
/// degradation is recorded in `owner.json`. The host runtime temp root an
/// isolating parent passed down comes first, because it keeps the bytes on the
/// host's data volume (#11125). The short invocation runtime root is the last
/// resort: it is usually a small tmpfs, and filling it fails every workload on
/// the host (#20914).
pub(crate) fn socket_safe_run_temp_dir(
    short: &str,
    prefix: &str,
    producer: Option<&str>,
) -> Result<(PathBuf, RuntimeTempPin, TempPlacement)> {
    // Resolved without creating anything: a root that cannot host a socket-safe
    // owner should not be materialized, and `ensure_runtime_tmp_dir` also runs
    // capacity preflight and automatic retention against whatever it is handed.
    let data_root = runtime_root()?;
    if fits_socket_safe_owner(&data_root) {
        let data_root = ensure_runtime_tmp_dir()?;
        let (path, pin) = managed_run_temp_dir_in_root(
            &data_root,
            short,
            prefix,
            producer,
            TempPlacement::DataRoot,
        )?;
        return Ok((path, pin, TempPlacement::DataRoot));
    }

    if let Some(host_root) = inherited_host_runtime_root() {
        fs::create_dir_all(&host_root).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!(
                    "create host runtime temp root {}",
                    host_root.display()
                )),
            )
        })?;
        // A full host volume is reported, never spilled into memory-backed temp.
        crate::capacity::preflight_capacity(
            &host_root,
            "host runtime temporary storage",
            crate::capacity::CapacityReserve::configured_for_path(&host_root),
        )
        .into_result()?;
        let (path, pin) = managed_run_temp_dir_in_root(
            &host_root,
            short,
            prefix,
            producer,
            TempPlacement::HostRuntimeRoot,
        )?;
        return Ok((path, pin, TempPlacement::HostRuntimeRoot));
    }

    let fallback_root = crate::engine::invocation::invocation_runtime_root()?;
    fs::create_dir_all(&fallback_root).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!(
                "create socket-safe runtime temp root {}",
                fallback_root.display()
            )),
        )
    })?;
    // The `.t` suffix keeps the fallback owner from colliding with the
    // invocation's own STATE_DIR (`<short>`) and ARTIFACT_DIR (`<short>.a`)
    // siblings under the same root.
    let name = format!("{short}.t");
    // Fail closed rather than hand out a path no socket can live under. The
    // error already names the override env var, which is the operator's way out.
    crate::engine::invocation::enforce_path_budget(&fallback_root.join(&name))?;
    let (path, pin) = managed_run_temp_dir_in_root(
        &fallback_root,
        &name,
        prefix,
        producer,
        TempPlacement::InvocationRuntimeRoot,
    )?;
    Ok((path, pin, TempPlacement::InvocationRuntimeRoot))
}

fn managed_run_temp_dir_in_root(
    root: &Path,
    name: &str,
    prefix: &str,
    producer: Option<&str>,
    placement: TempPlacement,
) -> Result<(PathBuf, RuntimeTempPin)> {
    let path = root.join(name);
    // Cleanup ignores this short-lived staging name. Renaming after durable owner
    // metadata and a live pin exist prevents cleanup from observing a half-owned run.
    let staging = root.join(format!(
        "{ALLOCATION_STAGING_PREFIX}{}",
        uuid::Uuid::new_v4()
    ));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    if producer == Some(shared_cache::PRODUCER) {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&staging).map_err(|error| {
        Error::internal_io(error.to_string(), Some(format!("create temp dir {prefix}")))
    })?;
    let owner = RuntimeRunOwner {
        schema: RUN_OWNER_SCHEMA.to_string(),
        owner_id: uuid::Uuid::new_v4().to_string(),
        owner_pid: std::process::id(),
        linux_starttime_ticks: crate::process::linux_process_starttime_ticks(std::process::id())
            .ok()
            .flatten(),
        process_start_identity: crate::process::process_start_identity(std::process::id())
            .ok()
            .flatten(),
        run_id: None,
        invocation_ids: Vec::new(),
        state: initial_owner_state(producer).to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        completed_at: None,
        reason: None,
        producer: producer.map(str::to_string),
        placement: placement.owner_value(),
        allocation_prefix: (!name.starts_with(prefix)).then(|| prefix.to_string()),
        scratch: None,
    };
    if let Err(error) = write_run_owner(&staging, &owner) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    match pin_runtime_temp_dir(&staging) {
        Ok(_) => match fs::rename(&staging, &path) {
            Ok(()) => Ok((
                path.clone(),
                RuntimeTempPin {
                    path: path.join(RUNTIME_TEMP_PIN_FILE),
                },
            )),
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                Err(Error::internal_io(
                    error.to_string(),
                    Some(format!("publish temp dir {prefix}")),
                ))
            }
        },
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error)
        }
    }
}

fn initial_owner_state(_producer: Option<&str>) -> &'static str {
    #[cfg(unix)]
    if _producer == Some(shared_cache::PRODUCER) {
        return "cache";
    }
    "active"
}

pub(crate) fn mark_run_dir_succeeded(path: &Path) -> bool {
    update_run_owner(path, "succeeded", "successful teardown")
}

pub(crate) fn teardown_runtime_temp(
    path: &Path,
    alias: Option<&Path>,
    pin: Option<RuntimeTempPin>,
) {
    let succeeded = mark_run_dir_succeeded(path);
    if let Some(alias) = alias {
        let _ = fs::remove_file(alias);
    }
    drop(pin);
    if !succeeded {
        return;
    }
    if let Ok(metadata) = fs::symlink_metadata(path) {
        let _ = remove_runtime_tmp_entry(path, &metadata);
    }
}

pub(crate) fn retain_failed_run_dir(path: &Path) {
    update_run_owner(path, "failed", "owner exited before successful teardown");
}

pub(crate) fn bind_run_dir_owner(
    path: &Path,
    run_id: Option<&str>,
    invocation_id: Option<&str>,
) -> Result<()> {
    path.parent().ok_or_else(|| {
        Error::validation_invalid_argument(
            "runDir",
            "managed run directory has no runtime root",
            Some(path.display().to_string()),
            None,
        )
    })?;
    let _lock = FsIndexLock::acquire_in(path, RUN_OWNER_LOCK).map_err(|error| {
        Error::internal_unexpected(format!(
            "bind runtime run owner {}: {}",
            path.display(),
            error
        ))
    })?;
    let mut owner = read_run_owner(path)?;
    if let Some(run_id) = run_id {
        owner.run_id = Some(run_id.to_string());
    }
    if let Some(invocation_id) = invocation_id {
        if !owner.invocation_ids.iter().any(|id| id == invocation_id) {
            owner.invocation_ids.push(invocation_id.to_string());
        }
    }
    write_run_owner(path, &owner)
}

mod owner_support {
    use super::*;

    pub(super) fn update_run_owner(path: &Path, state: &str, reason: &str) -> bool {
        if !path.is_dir() || path.parent().is_none() {
            return false;
        }
        let Ok(_lock) = FsIndexLock::acquire_in(path, RUN_OWNER_LOCK) else {
            return false;
        };
        let Ok(mut owner) = read_run_owner(path) else {
            return false;
        };
        if owner.state != "active" {
            return owner.state == state;
        }
        owner.state = state.to_string();
        owner.completed_at = Some(chrono::Utc::now().to_rfc3339());
        owner.reason = Some(reason.to_string());
        write_run_owner(path, &owner).is_ok()
    }

    pub(super) fn read_run_owner(path: &Path) -> Result<RuntimeRunOwner> {
        let owner_path = path.join(RUN_OWNER_FILE);
        let raw = fs::read_to_string(&owner_path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("read runtime run owner {}", owner_path.display())),
            )
        })?;
        let owner: RuntimeRunOwner = serde_json::from_str(&raw).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some(format!("parse runtime run owner {}", owner_path.display())),
            )
        })?;
        if owner.schema != RUN_OWNER_SCHEMA || owner.owner_id.is_empty() || owner.owner_pid == 0 {
            return Err(Error::validation_invalid_argument(
                "runtime_run_owner",
                "runtime run owner record has an unrecognized contract",
                Some(owner_path.display().to_string()),
                None,
            ));
        }
        Ok(owner)
    }

    pub(super) fn write_run_owner(path: &Path, owner: &RuntimeRunOwner) -> Result<()> {
        let owner_path = path.join(RUN_OWNER_FILE);
        let temporary = path.join(format!("{RUN_OWNER_FILE}.tmp-{}", uuid::Uuid::new_v4()));
        let raw = serde_json::to_vec_pretty(owner).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize runtime run owner".to_string()),
            )
        })?;
        fs::write(&temporary, raw).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("write runtime run owner {}", temporary.display())),
            )
        })?;
        fs::rename(&temporary, &owner_path).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            Error::internal_io(
                error.to_string(),
                Some(format!(
                    "replace runtime run owner {}",
                    owner_path.display()
                )),
            )
        })
    }

    pub(super) enum RuntimeTempPinState {
        Active(u32),
        Dead,
        Malformed(String),
        Absent,
    }

    pub(super) fn runtime_temp_pin_state(dir: &Path) -> RuntimeTempPinState {
        let path = dir.join(RUNTIME_TEMP_PIN_FILE);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return RuntimeTempPinState::Absent;
            }
            Err(error) => {
                return RuntimeTempPinState::Malformed(format!(
                "runtime temp pin cannot be inspected ({error}); remove {} after verifying no active owner",
                path.display()
            ));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return RuntimeTempPinState::Malformed(format!(
                "runtime temp pin is not a regular file; remove {} after verifying no active owner",
                path.display()
            ));
        }
        let record = match fs::read_to_string(&path) {
            Ok(record) => record,
            Err(error) => {
                return RuntimeTempPinState::Malformed(format!(
                "runtime temp pin cannot be read ({error}); remove {} after verifying no active owner",
                path.display()
            ));
            }
        };
        let mut lines = record.lines();
        let schema = lines.next();
        let owner_pid = lines.next();
        if lines.next().is_some()
            || schema != Some(RUNTIME_TEMP_PIN_SCHEMA_LINE)
            || !matches!(owner_pid, Some(line) if line.starts_with("owner_pid="))
        {
            return RuntimeTempPinState::Malformed(format!(
            "runtime temp pin has an unrecognized contract; remove {} after verifying no active owner",
            path.display()
        ));
        }
        let owner_pid = owner_pid
            .and_then(|line| line.strip_prefix("owner_pid="))
            .and_then(|pid| pid.parse::<u32>().ok())
            .filter(|pid| *pid > 0);
        let Some(owner_pid) = owner_pid else {
            return RuntimeTempPinState::Malformed(format!(
            "runtime temp pin has an invalid owner PID; remove {} after verifying no active owner",
            path.display()
        ));
        };

        if homeboy_engine_primitives::command::process_is_running(owner_pid) {
            RuntimeTempPinState::Active(owner_pid)
        } else {
            RuntimeTempPinState::Dead
        }
    }

    pub(super) fn inspection_owner_protection(owner: &RuntimeRunOwner) -> Option<String> {
        if let Some(reason) = owner
            .scratch
            .as_ref()
            .and_then(scratch::ScratchLease::protection)
        {
            return Some(reason);
        }
        if let Some(invocation_id) = owner
            .invocation_ids
            .iter()
            .find(|id| crate::engine::invocation::InvocationGuard::lease_is_active(id))
        {
            return Some(format!("invocation lease {invocation_id} is active"));
        }
        if let Some(run_id) = owner.run_id.as_deref() {
            match crate::observation::ObservationStore::open_initialized()
                .and_then(|store| store.get_run(run_id))
            {
                Ok(Some(run)) if run.status == "running" => {
                    return Some(format!("persisted run {run_id} is active"));
                }
                Err(error) if error.is_storage_exhausted() => {
                    return Some(format!(
                        "cannot confirm that run {run_id} has ended: {}",
                        error.message
                    ));
                }
                _ => {}
            }
        }
        None
    }

    pub(super) fn owner_process_identity_matches(owner: &RuntimeRunOwner) -> bool {
        matches!(
            crate::process::process_identity_state_with_start_identity(
                owner.owner_pid,
                owner.linux_starttime_ticks,
                owner.process_start_identity.as_ref(),
            ),
            crate::process::ProcessIdentityState::Live
        )
    }

    pub(super) fn managed_deletion_protection(
        path: &Path,
        inspected: &RuntimeRunOwner,
        age_seconds: u64,
    ) -> Option<String> {
        match read_run_owner(path) {
            Ok(current) => {
                if current.owner_id != inspected.owner_id
                    || current.run_id != inspected.run_id
                    || current.invocation_ids != inspected.invocation_ids
                    || current.state != inspected.state
                {
                    return Some("runtime run ownership changed after inspection".to_string());
                }
                if let Some(reason) = inspection_owner_protection(&current) {
                    return Some(reason);
                }
                if current.state == "active" && owner_process_identity_matches(&current) {
                    return Some(format!(
                        "runtime run owner PID {} is running",
                        current.owner_pid
                    ));
                }
            }
            Err(_)
                if inspected.state == "corrupt" && age_seconds >= CORRUPT_OWNER_GRACE.as_secs() => {
            }
            Err(_) => return Some("runtime run ownership changed after inspection".to_string()),
        }
        match runtime_temp_pin_state(path) {
            RuntimeTempPinState::Active(pid) => {
                Some(format!("runtime temp pin owner PID {pid} is running"))
            }
            RuntimeTempPinState::Malformed(reason)
                if age_seconds < CORRUPT_OWNER_GRACE.as_secs() =>
            {
                Some(format!("{reason}; protected during quarantine grace"))
            }
            RuntimeTempPinState::Malformed(_)
            | RuntimeTempPinState::Dead
            | RuntimeTempPinState::Absent => None,
        }
    }

    /// The explicit runtime-temp root, when the operator pinned one.
    pub(super) fn runtime_root_override() -> Option<PathBuf> {
        let value = env::var(runtime_tmpdir_env()).ok()?;
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }

    /// The active runtime-temp root: where new allocations land, and the
    /// directory exported to every child process as `TMPDIR`.
    ///
    /// This resolves under the **data** root, not the config root. Runtime temp
    /// is high-churn, machine-local, reconstructable bytes — a compiler
    /// launched by a Homeboy workload writes its intermediates here — so it
    /// belongs on the same volume an operator moves with `HOMEBOY_DATA_DIR`.
    ///
    /// It also makes the local resolver agree with the remote-shell protocol
    /// this same file already ships in [`RuntimeTempOwner::remote_shell_command`],
    /// which has always resolved `$HOMEBOY_DATA_DIR/runtime/tmp` ->
    /// `$XDG_DATA_HOME/homeboy/runtime/tmp` -> `$HOME/.local/share/homeboy/runtime/tmp`.
    /// The two resolvers disagreeing is the mechanism behind #11125: moving
    /// storage to a large volume moved everything except the bytes that
    /// actually grow.
    pub(super) fn runtime_root() -> Result<PathBuf> {
        if let Some(override_dir) = runtime_root_override().or_else(paths::hermetic_runtime_root) {
            return Ok(override_dir);
        }

        Ok(paths::homeboy_data()?.join("runtime").join("tmp"))
    }

    /// The host runtime temp root an isolating parent passed down, when it can
    /// host a socket-safe owner.
    pub(super) fn inherited_host_runtime_root() -> Option<PathBuf> {
        let root = PathBuf::from(env::var(HOST_RUNTIME_TMPDIR_ENV).ok()?.trim());
        (root.is_absolute() && fits_socket_safe_owner(&root)).then_some(root)
    }

    /// Whether a socket-safe owner directly under `root` satisfies the
    /// `sockaddr_un` budget. Every short id has the same length.
    pub(super) fn fits_socket_safe_owner(root: &Path) -> bool {
        crate::engine::invocation::enforce_path_budget(
            &root.join("0".repeat(SHORT_INVOCATION_ID_LEN)),
        )
        .is_ok()
    }

    pub(super) fn runtime_tmpdir_env() -> String {
        crate::product_identity::PRODUCT_IDENTITY.env_var("RUNTIME_TMPDIR")
    }
}
use owner_support::*;

mod inode_free_lock;
pub(super) mod scratch;
#[cfg(unix)]
pub(super) mod shared_cache;
mod storage;
use storage::*;

/// Inspected/planned/removed byte totals shared across cleanup output DTOs.
/// Flattened into the parent structs so the JSON wire format keeps
/// `inspected_count`, `planned_size_bytes`, and `removed_size_bytes` as
/// top-level keys.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CleanupSizeTotals {
    pub inspected_count: usize,
    pub planned_size_bytes: u64,
    pub removed_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RuntimeTempCleanupOutput {
    pub command: &'static str,
    pub dry_run: bool,
    pub runtime_tmp_root: String,
    pub older_than_days: u64,
    pub managed_older_than_days: u64,
    pub run_max_bytes: u64,
    pub run_max_count: usize,
    pub prefix: Option<String>,
    #[serde(flatten)]
    pub totals: CleanupSizeTotals,
    pub planned_count: usize,
    pub removed_count: usize,
    pub skipped_count: usize,
    pub planned_allocated_bytes: u64,
    pub removed_allocated_bytes: u64,
    pub verified_reclaimed_bytes: u64,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub rows: Vec<RuntimeTempCleanupRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTempCleanupRow {
    pub path: String,
    pub name: String,
    pub action: String,
    pub reason: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub verified_reclaimed_bytes: u64,
    pub owner_id: Option<String>,
    pub owner_pid: Option<u32>,
    pub owner_state: Option<String>,
    pub producer: Option<String>,
    pub run_id: Option<String>,
    pub age_seconds: Option<u64>,
    pub protection_reason: Option<String>,
}

/// Filesystem evidence captured when a cleanup candidate could not be removed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RuntimeTempCleanupFailure {
    pub candidate_path: String,
    pub os_error: String,
}

const RUNTIME_TEMP_REMOVAL_FAILURE_REASON_PREFIX: &str = "failed to remove runtime tmp entry: ";

impl Serialize for RuntimeTempCleanupRow {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let failure = runtime_temp_failure_presentation(self);
        let field_count = 7
            + self.owner_id.is_some() as usize
            + self.owner_pid.is_some() as usize
            + self.owner_state.is_some() as usize
            + self.producer.is_some() as usize
            + self.run_id.is_some() as usize
            + self.age_seconds.is_some() as usize
            + self.protection_reason.is_some() as usize
            + failure.is_some() as usize;
        let mut row = serializer.serialize_struct("RuntimeTempCleanupRow", field_count)?;
        row.serialize_field("path", &self.path)?;
        row.serialize_field("name", &self.name)?;
        row.serialize_field("action", &self.action)?;
        row.serialize_field("reason", &self.reason)?;
        row.serialize_field("size_bytes", &self.size_bytes)?;
        row.serialize_field("allocated_bytes", &self.allocated_bytes)?;
        row.serialize_field("verified_reclaimed_bytes", &self.verified_reclaimed_bytes)?;
        if let Some(owner_id) = &self.owner_id {
            row.serialize_field("owner_id", owner_id)?;
        }
        if let Some(owner_pid) = self.owner_pid {
            row.serialize_field("owner_pid", &owner_pid)?;
        }
        if let Some(owner_state) = &self.owner_state {
            row.serialize_field("owner_state", owner_state)?;
        }
        if let Some(producer) = &self.producer {
            row.serialize_field("producer", producer)?;
        }
        if let Some(run_id) = &self.run_id {
            row.serialize_field("run_id", run_id)?;
        }
        if let Some(age_seconds) = self.age_seconds {
            row.serialize_field("age_seconds", &age_seconds)?;
        }
        if let Some(protection_reason) = &self.protection_reason {
            row.serialize_field("protection_reason", protection_reason)?;
        }
        if let Some(failure) = failure {
            row.serialize_field("failure", &failure)?;
        }
        row.end()
    }
}

fn runtime_temp_failure_presentation(
    row: &RuntimeTempCleanupRow,
) -> Option<RuntimeTempCleanupFailure> {
    (row.action == "failed").then(|| RuntimeTempCleanupFailure {
        candidate_path: row.path.clone(),
        os_error: row
            .reason
            .strip_prefix(RUNTIME_TEMP_REMOVAL_FAILURE_REASON_PREFIX)
            .unwrap_or(&row.reason)
            .to_string(),
    })
}

type RuntimeTempEntryRemover = fn(&Path, &fs::Metadata) -> std::io::Result<()>;

pub fn cleanup_runtime_tmp_bounded(
    options: RuntimeTempCleanupOptions<'_>,
) -> Result<RuntimeTempCleanupOutput> {
    cleanup_runtime_tmp_bounded_with_remover(options, remove_runtime_tmp_entry)
}

/// Reap socket-safe invocation temp directories on the daemon's maintenance tick.
pub(crate) fn reap_invocation_temp_dirs(is_terminal_job: impl Fn(&str) -> bool) {
    let Ok(root) = crate::engine::invocation::invocation_runtime_root() else {
        return;
    };
    let ttl = std::env::var("HOMEBOY_INVOCATION_TMP_TTL_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(6 * 60 * 60);
    reap_invocation_temp_dirs_in(&root, Duration::from_secs(ttl), is_terminal_job);
}

fn reap_invocation_temp_dirs_in(
    root: &Path,
    ttl: Duration,
    is_terminal_job: impl Fn(&str) -> bool,
) {
    // The shared root also contains state/artifact directories and symlinks to
    // the durable data volume. Only consider actual socket-safe temp dirs.
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .and_then(|name| name.strip_suffix(".t"))
            .is_some_and(is_short_invocation_id)
        {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let owner = read_run_owner(&path).ok();
        let created = owner
            .as_ref()
            .and_then(|owner| {
                chrono::DateTime::parse_from_rfc3339(&owner.created_at)
                    .ok()
                    .map(std::time::SystemTime::from)
            })
            .or_else(|| metadata.modified().ok());
        let expired = created
            .and_then(|created| now.duration_since(created).ok())
            .is_some_and(|age| age >= ttl);
        let terminal = owner
            .as_ref()
            .and_then(|owner| owner.run_id.as_deref())
            .is_some_and(&is_terminal_job);
        if !(terminal || expired) {
            continue;
        }
        if let Some(owner) = owner {
            if managed_deletion_protection(&path, &owner, ttl.as_secs()).is_some() {
                continue;
            }
        } else if !matches!(
            runtime_temp_pin_state(&path),
            RuntimeTempPinState::Absent | RuntimeTempPinState::Dead
        ) {
            continue;
        }
        let _ = remove_runtime_tmp_entry(&path, &metadata);
    }
    reap_stale_invocation_dirs(root, ttl);
}

/// Remove the state and artifact directories, and temp aliases, that killed
/// invocations left under the invocation runtime root.
///
/// The directories themselves carry no owner record, because the workload owns
/// their contents. The invocation's temp owner, reached through its `.t`
/// sibling, is what proves it is live: leases sit in the creator's config
/// root, which this process cannot see for an isolated gate.
fn reap_stale_invocation_dirs(root: &Path, ttl: Duration) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let alias = name.strip_suffix(".t");
        let id = alias.or_else(|| name.strip_suffix(".a")).unwrap_or(name);
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let expected_kind = if alias.is_some() {
            metadata.file_type().is_symlink()
        } else {
            metadata.is_dir()
        };
        let expired = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= ttl);
        if !is_short_invocation_id(id)
            || !expected_kind
            || !expired
            || invocation_is_live(root, id, ttl)
        {
            continue;
        }
        let _ = remove_runtime_tmp_entry(&path, &metadata);
    }
}

fn is_short_invocation_id(id: &str) -> bool {
    id.len() == SHORT_INVOCATION_ID_LEN
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn invocation_is_live(root: &Path, id: &str, ttl: Duration) -> bool {
    if crate::engine::invocation::InvocationGuard::lease_is_active(&format!("inv-{id}")) {
        return true;
    }
    let temp = root.join(format!("{id}.t"));
    match read_run_owner(&temp) {
        Ok(owner) => managed_deletion_protection(&temp, &owner, ttl.as_secs()).is_some(),
        Err(_) => matches!(
            runtime_temp_pin_state(&temp),
            RuntimeTempPinState::Active(_)
        ),
    }
}

/// Read the current global cleanup owner without acquiring the cleanup lock.
/// This is used when capacity admission must explain why reclamation is busy.
pub fn runtime_temp_cleanup_lock_status() -> Option<serde_json::Value> {
    cleanup_support::cleanup_lock_status(&runtime_root().ok()?, CLEANUP_LOCK_STALE_AFTER)
}

/// Sweep the active runtime-temp root, then drain socket-safe fallback owners.
fn cleanup_runtime_tmp_bounded_with_remover(
    options: RuntimeTempCleanupOptions<'_>,
    remover: RuntimeTempEntryRemover,
) -> Result<RuntimeTempCleanupOutput> {
    let mut output = cleanup_runtime_tmp_root(
        runtime_root()?,
        options,
        remover,
        RootSweepScope::All,
        #[cfg(test)]
        || {},
    )?;

    // Drain socket-safe fallback owners. `socket_safe_run_temp_dir` places an
    // owner here when the data-volume path cannot satisfy the `sockaddr_un`
    // budget, so on a long-`$HOME` host this is where the durable temp bytes
    // actually accumulate. Not sweeping it would leak them permanently — the
    // #11125 failure mode, moved to a new root.
    if let Some(fallback) = socket_safe_fallback_root() {
        // Candidates, not rows: retained runs walked past in the active root
        // must not starve the fallback drain.
        let remaining = options.limit.max(1).saturating_sub(output.planned_count);
        // The row bound and wall-clock budget are shared with the active root
        // so the aggregate sweep stays bounded; exhausting either defers the
        // drain to the next invocation (#14221).
        if remaining > 0 && !options.budget_spent() {
            let mut fallback_options = options;
            fallback_options.cursor = None;
            fallback_options.limit = remaining;
            let drained = cleanup_runtime_tmp_root(
                fallback,
                fallback_options,
                remover,
                // Managed-only. This root also holds every live invocation's
                // STATE_DIR and ARTIFACT_DIR, which carry no owner record and
                // are owned by the invocation lease, not by this sweep.
                // Treating them as unmanaged strays would delete the working
                // directories of running workloads.
                RootSweepScope::ManagedOnly,
                #[cfg(test)]
                || {},
            )?;
            merge_runtime_temp_cleanup(&mut output, drained);
        } else {
            output.has_more = true;
        }
    }

    Ok(output)
}

/// The socket-safe fallback root, when this host actually has bytes there.
///
/// This root is shared: it also holds the state and artifact directories of
/// every live invocation on the machine, including other processes'. So it is
/// swept only when there is a reason to, which is either of
///
/// 1. the current configuration would allocate a fallback owner here, or
/// 2. a previous configuration already did.
///
/// (2) is not redundant. An operator who moves `HOMEBOY_DATA_DIR` to a shorter
/// path stops producing fallback owners but does not reclaim the ones already
/// written, and abandoning them is the #11125 leak with a new address.
fn socket_safe_fallback_root() -> Option<PathBuf> {
    let fallback = crate::engine::invocation::invocation_runtime_root().ok()?;
    if !fallback.is_dir() {
        return None;
    }
    // Under the `HOMEBOY_INVOCATION_RUNTIME_DIR` override these can name the
    // same directory; sweeping it twice would double-count every row.
    let active = runtime_root().ok()?;
    if fallback == active {
        return None;
    }

    if !fits_socket_safe_owner(&active) || root_holds_fallback_owner(&fallback) {
        return Some(fallback);
    }
    None
}

/// Length of a `short_invocation_id`, which is the whole name of a socket-safe
/// managed temp directory.
const SHORT_INVOCATION_ID_LEN: usize = 10;

/// Whether a managed entry satisfies `cleanup --prefix`.
///
/// A socket-safe owner's directory name is its short id, so the prefix it was
/// allocated under lives in `owner.json` instead. Falling back to the record
/// keeps `--prefix homeboy-invocation-tmp` selecting invocation temp after
/// #14384 shortened the name. The record is only read when the cheap name test
/// fails, so an unfiltered sweep costs nothing extra.
fn managed_entry_matches_prefix(path: &Path, name: &str, prefix: &str) -> bool {
    if name.starts_with(prefix) {
        return true;
    }
    read_run_owner(path)
        .ok()
        .and_then(|owner| owner.allocation_prefix)
        .is_some_and(|recorded| recorded.starts_with(prefix))
}

fn root_holds_fallback_owner(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        read_run_owner(&entry.path())
            .ok()
            .and_then(|owner| owner.placement)
            .is_some()
    })
}

/// Which entries a single-root sweep is allowed to consider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootSweepScope {
    /// Managed owners plus unmanaged strays: the contract for a root Homeboy
    /// owns end to end.
    All,
    /// Managed owners only, for a shared root that also holds directories
    /// belonging to another lifecycle.
    ManagedOnly,
}

/// Fold a fallback-root sweep into the active-root report.
///
/// Row order is preserved (active root first) and the reported
/// `runtime_tmp_root` stays the active root, so the primary contract is
/// unchanged. `next_cursor` also stays the active root's, because the
/// fallback drain restarts each invocation and has no page to resume.
fn merge_runtime_temp_cleanup(
    output: &mut RuntimeTempCleanupOutput,
    drained: RuntimeTempCleanupOutput,
) {
    output.totals.inspected_count += drained.totals.inspected_count;
    output.totals.planned_size_bytes += drained.totals.planned_size_bytes;
    output.totals.removed_size_bytes += drained.totals.removed_size_bytes;
    output.planned_count += drained.planned_count;
    output.removed_count += drained.removed_count;
    output.skipped_count += drained.skipped_count;
    output.planned_allocated_bytes += drained.planned_allocated_bytes;
    output.removed_allocated_bytes += drained.removed_allocated_bytes;
    output.verified_reclaimed_bytes += drained.verified_reclaimed_bytes;
    output.has_more |= drained.has_more;
    output.rows.extend(drained.rows);
}

fn cleanup_runtime_tmp_root(
    root: PathBuf,
    options: RuntimeTempCleanupOptions<'_>,
    remover: RuntimeTempEntryRemover,
    scope: RootSweepScope,
    #[cfg(test)] after_listing: impl FnOnce(),
) -> Result<RuntimeTempCleanupOutput> {
    let lock = acquire_cleanup_lock(&root, "runtime-temp.cleanup")?;
    let mut output = RuntimeTempCleanupOutput {
        command: "self.cleanup-runtime-tmp",
        dry_run: !options.apply,
        runtime_tmp_root: root.display().to_string(),
        older_than_days: options.older_than_days,
        managed_older_than_days: options
            .managed_older_than_days
            .unwrap_or(options.older_than_days),
        run_max_bytes: options.run_max_bytes,
        run_max_count: options.run_max_count,
        prefix: options.prefix.map(str::to_string),
        totals: CleanupSizeTotals {
            inspected_count: 0,
            planned_size_bytes: 0,
            removed_size_bytes: 0,
        },
        planned_count: 0,
        removed_count: 0,
        skipped_count: 0,
        planned_allocated_bytes: 0,
        removed_allocated_bytes: 0,
        verified_reclaimed_bytes: 0,
        has_more: false,
        next_cursor: None,
        rows: Vec::new(),
    };

    let now = SystemTime::now();
    let cutoff = now
        .checked_sub(Duration::from_secs(
            options.older_than_days.saturating_mul(86_400),
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let Some(listing) = read_existing(fs::read_dir(&root), || format!("read {}", root.display()))?
    else {
        return Ok(output);
    };
    let mut entries = Vec::new();
    for entry in listing {
        if let Some(entry) = read_existing(entry, || format!("read entry in {}", root.display()))? {
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| entry.file_name());

    let mut managed = Vec::new();
    let mut unmanaged = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        if name == CLEANUP_LOCK_DIR || name == CLEANUP_LOCK_CLAIM.name {
            continue;
        }
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(ALLOCATION_STAGING_PREFIX))
        {
            let fresh = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age <= CLEANUP_LOCK_STALE_AFTER);
            if fresh {
                continue;
            }
        }
        if entry.path().join(RUN_OWNER_FILE).is_file() {
            managed.push(entry);
        } else if scope == RootSweepScope::All {
            unmanaged.push(entry);
        }
    }

    #[cfg(test)]
    after_listing();

    managed.sort_by(|left, right| {
        unique_name_timestamp(&right.file_name().to_string_lossy())
            .cmp(&unique_name_timestamp(&left.file_name().to_string_lossy()))
            .then_with(|| right.file_name().cmp(&left.file_name()))
    });
    let (cursor_phase, cursor_name, mut retained_count, mut retained_bytes) = options
        .cursor
        .and_then(parse_runtime_cursor)
        .unwrap_or(("managed", None, 0, 0));
    let start = if cursor_phase == "unmanaged" {
        managed.len()
    } else {
        cursor_name
            .as_deref()
            .and_then(|cursor| {
                let cursor_timestamp = unique_name_timestamp(cursor);
                managed.iter().position(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let timestamp = unique_name_timestamp(&name);
                    timestamp < cursor_timestamp
                        || (timestamp == cursor_timestamp && name.as_str() < cursor)
                })
            })
            .unwrap_or(0)
    };
    // The walk stays newest-first: count and byte retention keep the *newest*
    // failed runs, so `retained_count`/`retained_bytes` must accrue in that
    // order. What `limit` bounds is reclaim candidates, not the retained runs
    // the walk has to pass to reach them. Bounding inspection instead let a
    // steady stream of fresh runs fill every page: each pass inspected the
    // newest `limit` entries, all retained, and never reached the old
    // reclaimable backlog behind them (`planned_count: 0` over 290 GB). The
    // retained runs walked past are themselves bounded by the count and byte
    // budgets, and the deadline bounds the rest.
    let limit = options.limit.max(1);
    let mut next = start;
    let mut managed_has_more = false;
    let mut page_last_name = None;
    let mut managed_candidates = 0usize;
    let mut managed_decisions = Vec::new();
    while next < managed.len() && managed_candidates < limit && !managed_has_more {
        // The first page always runs so a spent budget still makes progress.
        if next > start && options.budget_spent() {
            break;
        }
        // Each entry yields at most one candidate, so sizing the page to the
        // remaining candidate budget keeps the pass within `limit`.
        let page_end = next
            .saturating_add(limit - managed_candidates)
            .min(managed.len());
        page_last_name = Some(
            managed[page_end - 1]
                .file_name()
                .to_string_lossy()
                .to_string(),
        );
        let page = &managed[next..page_end];
        next = page_end;

        let mut managed_inspections = Vec::new();
        for entry in page {
            // Planning reads only the owner record and pin for every entry; the
            // recursive storage walk below is skipped for size-independent
            // candidates and bounded by the budget for the rest (#14221, #15724).
            lock.heartbeat()?;
            let path = entry.path();
            let Some(metadata) = runtime_entry_metadata(&path)? else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if options
                .prefix
                .is_some_and(|prefix| !managed_entry_matches_prefix(&path, &name, prefix))
            {
                output.skipped_count += 1;
                output
                    .rows
                    .push(skip_row(path, name, "entry does not match prefix"));
                continue;
            }
            if metadata.file_type().is_symlink()
                || !metadata.is_dir()
                || !path_is_within_root(&path, &root)
            {
                output.skipped_count += 1;
                output.rows.push(skip_row(
                    path,
                    name,
                    "managed run path is not a safe directory",
                ));
                continue;
            }
            let (owner, metadata_warning) = match read_run_owner(&path) {
                Ok(owner) => (owner, None),
                Err(error) => {
                    // Keep quarantining bad owner records on surviving directories.
                    if runtime_entry_metadata(&path)?.is_none() {
                        continue;
                    }
                    let modified = metadata.modified().unwrap_or(SystemTime::now());
                    let age = SystemTime::now()
                        .duration_since(modified)
                        .unwrap_or_default();
                    let owner = RuntimeRunOwner {
                        schema: RUN_OWNER_SCHEMA.to_string(),
                        owner_id: format!("corrupt:{name}"),
                        owner_pid: 0,
                        linux_starttime_ticks: None,
                        process_start_identity: None,
                        run_id: None,
                        invocation_ids: Vec::new(),
                        state: "corrupt".to_string(),
                        created_at: chrono::DateTime::<chrono::Utc>::from(modified).to_rfc3339(),
                        completed_at: None,
                        reason: Some(error.message.clone()),
                        producer: None,
                        placement: None,
                        allocation_prefix: None,
                        scratch: None,
                    };
                    let warning = format!("owner metadata is corrupt: {}", error.message);
                    if age < CORRUPT_OWNER_GRACE {
                        let Some(storage) = path_storage_measure(&path)? else {
                            continue;
                        };
                        managed_inspections.push(ManagedRunInspection {
                            path: path.clone(),
                            name,
                            owner,
                            age_seconds: age.as_secs(),
                            size_bytes: storage.logical_bytes,
                            allocated_bytes: storage.allocated_bytes,
                            protection_reason: Some(format!(
                                "{warning}; protected during {}s quarantine grace",
                                CORRUPT_OWNER_GRACE.as_secs()
                            )),
                            metadata_warning: Some(warning),
                        });
                        continue;
                    }
                    (owner, Some(warning))
                }
            };
            let age_seconds = owner
                .completed_at
                .as_deref()
                .unwrap_or(&owner.created_at)
                .parse::<chrono::DateTime<chrono::Utc>>()
                .ok()
                .map(|time| {
                    chrono::Utc::now()
                        .signed_duration_since(time)
                        .num_seconds()
                        .max(0) as u64
                })
                .unwrap_or(0);
            let lifecycle_protection = inspection_owner_protection(&owner);
            #[cfg(unix)]
            let lifecycle_protection = lifecycle_protection.or_else(|| {
                if shared_cache::is_cache(&owner) {
                    shared_cache::try_cleanup_lease(&path).err()
                } else {
                    None
                }
            });
            let pin_state = runtime_temp_pin_state(&path);
            let protection_reason = lifecycle_protection.or_else(|| match pin_state {
                RuntimeTempPinState::Active(pid) => {
                    Some(format!("runtime temp pin owner PID {pid} is running"))
                }
                RuntimeTempPinState::Malformed(reason)
                    if age_seconds < CORRUPT_OWNER_GRACE.as_secs() =>
                {
                    Some(format!("{reason}; protected during quarantine grace"))
                }
                RuntimeTempPinState::Malformed(_) => None,
                RuntimeTempPinState::Dead | RuntimeTempPinState::Absent
                    if owner.state == "active" && owner_process_identity_matches(&owner) =>
                {
                    Some(format!(
                        "runtime run owner PID {} is running",
                        owner.owner_pid
                    ))
                }
                RuntimeTempPinState::Dead | RuntimeTempPinState::Absent => None,
            });
            // Terminal and age-expired entries are removable independently of
            // their size. Do not let a large tree delay discovering later cleanup
            // candidates; size is measured below only for retained-byte accounting.
            let age_expired = age_seconds
                >= options
                    .managed_older_than_days
                    .unwrap_or(options.older_than_days)
                    .saturating_mul(86_400);
            let size_independent_candidate = metadata_warning.is_some()
                || owner.state == "succeeded"
                || owner.scratch.is_some()
                || age_expired;
            // A protected entry's size is reported, never decided on, so a
            // spent budget skips its walk instead of measuring every live tree
            // left on the page.
            let storage = if (protection_reason.is_some() || !size_independent_candidate)
                && !options.budget_spent()
            {
                let Some(storage) = path_storage_measure(&path)? else {
                    continue;
                };
                storage
            } else {
                if protection_reason.is_none()
                    && !size_independent_candidate
                    && options.budget_spent()
                {
                    managed_has_more = true;
                }
                StorageMeasure {
                    logical_bytes: 0,
                    allocated_bytes: 0,
                }
            };
            managed_inspections.push(ManagedRunInspection {
                path: path.clone(),
                name,
                owner,
                age_seconds,
                size_bytes: storage.logical_bytes,
                allocated_bytes: storage.allocated_bytes,
                protection_reason,
                metadata_warning,
            });
        }

        managed_inspections.sort_by(|left, right| {
            left.age_seconds
                .cmp(&right.age_seconds)
                .then_with(|| left.path.cmp(&right.path))
        });
        for inspection in managed_inspections {
            let managed_older_than_days = options
                .managed_older_than_days
                .unwrap_or(options.older_than_days);
            let age_expired =
                inspection.age_seconds >= managed_older_than_days.saturating_mul(86_400);
            let exceeds_count = retained_count >= options.run_max_count;
            let exceeds_bytes =
                retained_bytes.saturating_add(inspection.size_bytes) > options.run_max_bytes;
            // An unprotected scratch lease has passed its TTL unpinned.
            let scratch_expired = inspection.owner.scratch.is_some();
            let eligible = inspection.metadata_warning.is_some()
                || inspection.owner.state == "succeeded"
                || scratch_expired
                || age_expired
                || exceeds_count
                || exceeds_bytes;
            let eligibility_reason = if inspection.protection_reason.is_some() || !eligible {
                None
            } else if let Some(warning) = inspection.metadata_warning.as_deref() {
                Some(format!("{warning}; quarantine grace expired"))
            } else if inspection.owner.state == "succeeded" {
                Some("successful run teardown is complete".to_string())
            } else if scratch_expired {
                Some("scratch allocation passed its TTL unpinned".to_string())
            } else if age_expired {
                Some("failed or interrupted run exceeded age retention".to_string())
            } else if exceeds_count {
                Some("failed or interrupted run exceeded count retention".to_string())
            } else {
                Some("failed or interrupted run exceeded byte retention".to_string())
            };
            if inspection.protection_reason.is_none() && eligibility_reason.is_none() {
                retained_count += 1;
                retained_bytes = retained_bytes.saturating_add(inspection.size_bytes);
            }
            if eligibility_reason.is_some() {
                managed_candidates += 1;
            }
            managed_decisions.push((inspection, eligibility_reason));
        }
    }
    if next < managed.len() {
        managed_has_more = true;
    }
    // Candidate-first, oldest-first rows: bounded presentations surface what
    // the pass plans to reclaim before the retained runs it walked past.
    managed_decisions.sort_by(|left, right| {
        right
            .1
            .is_some()
            .cmp(&left.1.is_some())
            .then_with(|| right.0.age_seconds.cmp(&left.0.age_seconds))
            .then_with(|| left.0.path.cmp(&right.0.path))
    });
    for (inspection, eligibility_reason) in managed_decisions {
        // Removal is the phase that actually reclaims bytes, so a spent budget
        // stops it rather than abandoning the rows it already applied.
        if options.apply && options.budget_spent() {
            managed_has_more = true;
            break;
        }
        lock.heartbeat()?;
        output.totals.inspected_count += 1;
        let mut row = RuntimeTempCleanupRow {
            path: inspection.path.display().to_string(),
            name: inspection.name,
            action: "skip".to_string(),
            reason: String::new(),
            size_bytes: inspection.size_bytes,
            allocated_bytes: inspection.allocated_bytes,
            verified_reclaimed_bytes: 0,
            owner_id: Some(inspection.owner.owner_id.clone()),
            owner_pid: Some(inspection.owner.owner_pid),
            owner_state: Some(inspection.owner.state.clone()),
            producer: inspection.owner.producer.clone(),
            run_id: inspection.owner.run_id.clone(),
            age_seconds: Some(inspection.age_seconds),
            protection_reason: inspection.protection_reason.clone(),
        };
        if let Some(reason) = inspection.protection_reason {
            row.reason = reason;
            output.skipped_count += 1;
        } else if let Some(reason) = eligibility_reason {
            // Hold the exclusive cache lease through removal, not just inspection.
            #[cfg(unix)]
            let _cache_lease = if options.apply && shared_cache::is_cache(&inspection.owner) {
                match shared_cache::try_cleanup_lease(&inspection.path) {
                    Ok(lease) => Some(lease),
                    Err(protection) => {
                        row.reason = protection.clone();
                        row.protection_reason = Some(protection);
                        output.skipped_count += 1;
                        output.rows.push(row);
                        continue;
                    }
                }
            } else {
                None
            };
            if options.apply {
                if let Some(protection) = managed_deletion_protection(
                    &inspection.path,
                    &inspection.owner,
                    inspection.age_seconds,
                ) {
                    row.reason = protection.clone();
                    row.protection_reason = Some(protection);
                    output.skipped_count += 1;
                    output.rows.push(row);
                    continue;
                }
            }
            row.action = if options.apply { "removed" } else { "remove" }.to_string();
            row.reason = reason;
            output.planned_count += 1;
            let mut measured_size = inspection.size_bytes;
            let mut measured_allocated = inspection.allocated_bytes;
            if options.apply {
                if measured_size == 0 && inspection.path.exists() {
                    if let Ok(Some(storage)) = path_storage_measure(&inspection.path) {
                        measured_size = storage.logical_bytes;
                        measured_allocated = storage.allocated_bytes;
                        row.size_bytes = measured_size;
                        row.allocated_bytes = measured_allocated;
                    }
                }
                output.totals.planned_size_bytes += measured_size;
                output.planned_allocated_bytes += measured_allocated;
                let available_before = filesystem_available_bytes(&inspection.path);
                let metadata = match ignore_missing(fs::symlink_metadata(&inspection.path)) {
                    Ok(Some(metadata)) => metadata,
                    Ok(None) => {
                        output.planned_count -= 1;
                        output.totals.planned_size_bytes -= measured_size;
                        output.planned_allocated_bytes -= measured_allocated;
                        continue;
                    }
                    Err(error) => {
                        record_removal_failure(&mut row, &inspection.path, &error);
                        output.rows.push(row);
                        continue;
                    }
                };
                if let Err(error) = lock.remove_entry(&inspection.path, &metadata, remover) {
                    record_removal_failure(&mut row, &inspection.path, &error);
                    output.rows.push(row);
                    continue;
                }
                if !inspection.path.exists() {
                    let verified = verified_reclaimed_bytes(
                        available_before,
                        filesystem_available_bytes(&inspection.path),
                        measured_allocated,
                    );
                    output.removed_count += 1;
                    output.totals.removed_size_bytes += measured_size;
                    output.removed_allocated_bytes += measured_allocated;
                    output.verified_reclaimed_bytes += verified;
                    row.verified_reclaimed_bytes = verified;
                }
            } else {
                output.totals.planned_size_bytes += measured_size;
                output.planned_allocated_bytes += measured_allocated;
            }
        } else {
            row.reason = "failed run evidence is within bounded retention".to_string();
            row.protection_reason = Some(row.reason.clone());
            output.skipped_count += 1;
        }
        output.rows.push(row);
    }

    let unmanaged_len = unmanaged.len();
    let unmanaged_start = if managed_has_more {
        unmanaged_len
    } else if cursor_phase == "unmanaged" {
        cursor_name
            .as_deref()
            .and_then(|cursor| {
                unmanaged
                    .iter()
                    .position(|entry| entry.file_name().to_string_lossy().as_ref() > cursor)
            })
            .unwrap_or(unmanaged_len)
    } else {
        0
    };
    // Same bound as the managed walk: `limit` caps reclaim candidates, so
    // fresh strays the walk passes cannot starve the old ones behind them.
    let mut unmanaged_next = unmanaged_start;
    let mut unmanaged_resume = if cursor_phase == "unmanaged" {
        cursor_name.clone()
    } else {
        None
    };
    for entry in unmanaged.iter().skip(unmanaged_start) {
        if output.planned_count >= limit || options.budget_spent() {
            break;
        }
        lock.heartbeat()?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        unmanaged_next += 1;
        unmanaged_resume = Some(name.clone());
        let Some(metadata) = runtime_entry_metadata(&path)? else {
            continue;
        };
        output.totals.inspected_count += 1;
        let mut row = RuntimeTempCleanupRow {
            path: path.display().to_string(),
            name: name.clone(),
            action: "skip".to_string(),
            reason: String::new(),
            size_bytes: 0,
            allocated_bytes: 0,
            verified_reclaimed_bytes: 0,
            owner_id: None,
            owner_pid: None,
            owner_state: None,
            producer: None,
            run_id: None,
            age_seconds: None,
            protection_reason: None,
        };

        if options
            .prefix
            .is_some_and(|prefix| !name.starts_with(prefix))
        {
            row.reason = "entry does not match prefix".to_string();
            output.skipped_count += 1;
        } else if metadata.file_type().is_symlink() {
            row.reason = "entry is a symlink".to_string();
            output.skipped_count += 1;
        } else if !path_is_within_root(&path, &root) {
            row.reason = "entry path is outside runtime tmp root".to_string();
            output.skipped_count += 1;
        } else if metadata.is_dir() {
            match runtime_temp_pin_state(&path) {
                RuntimeTempPinState::Active(owner_pid) => {
                    row.reason = format!("runtime temp pin owner PID {owner_pid} is running");
                    output.skipped_count += 1;
                }
                RuntimeTempPinState::Malformed(reason) => {
                    row.reason = reason;
                    output.skipped_count += 1;
                }
                RuntimeTempPinState::Dead | RuntimeTempPinState::Absent => {
                    if !cleanup_runtime_tmp_entry(
                        &path,
                        &metadata,
                        cutoff,
                        options.apply,
                        &mut row,
                        &mut output,
                        &lock,
                        remover,
                    )? {
                        continue;
                    }
                }
            }
        } else if metadata.modified().is_ok_and(|modified| modified > cutoff) {
            row.reason = "entry is newer than retention cutoff".to_string();
            output.skipped_count += 1;
        } else if !cleanup_runtime_tmp_entry(
            &path,
            &metadata,
            cutoff,
            options.apply,
            &mut row,
            &mut output,
            &lock,
            remover,
        )? {
            continue;
        }

        output.rows.push(row);
    }

    // A truncated unmanaged walk resumes after the last entry it reached.
    let unmanaged_has_more = unmanaged_next < unmanaged_len;
    if managed_has_more {
        output.has_more = true;
        output.next_cursor = page_last_name
            .map(|name| format_runtime_cursor("managed", &name, retained_count, retained_bytes));
    } else if unmanaged_has_more {
        output.has_more = true;
        output.next_cursor = Some(format_runtime_cursor(
            "unmanaged",
            unmanaged_resume.as_deref().unwrap_or(""),
            retained_count,
            retained_bytes,
        ));
    }

    Ok(output)
}

mod cleanup_support {
    use super::*;

    pub(super) fn ignore_missing<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn read_existing<T>(
        result: std::io::Result<T>,
        context: impl FnOnce() -> String,
    ) -> Result<Option<T>> {
        ignore_missing(result).map_err(|error| Error::from_io_error(&error, Some(context())))
    }

    pub(super) fn runtime_entry_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
        read_existing(fs::symlink_metadata(path), || {
            format!("read runtime tmp {}", path.display())
        })
    }

    pub(super) fn unique_name_timestamp(name: &str) -> u128 {
        name.rsplit('-')
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    pub(super) fn format_runtime_cursor(
        phase: &str,
        name: &str,
        retained_count: usize,
        retained_bytes: u64,
    ) -> String {
        format!("{phase}|{name}|{retained_count}|{retained_bytes}")
    }

    pub(super) fn parse_runtime_cursor(cursor: &str) -> Option<(&str, Option<String>, usize, u64)> {
        let mut fields = cursor.rsplitn(4, '|');
        let retained_bytes = fields.next()?.parse().ok()?;
        let retained_count = fields.next()?.parse().ok()?;
        let name = fields.next()?.to_string();
        let phase = fields.next().unwrap_or("managed");
        if !matches!(phase, "managed" | "unmanaged") {
            return None;
        }
        Some((phase, Some(name), retained_count, retained_bytes))
    }

    pub(super) fn skip_row(path: PathBuf, name: String, reason: &str) -> RuntimeTempCleanupRow {
        RuntimeTempCleanupRow {
            path: path.display().to_string(),
            name,
            action: "skip".to_string(),
            reason: reason.to_string(),
            size_bytes: 0,
            allocated_bytes: 0,
            verified_reclaimed_bytes: 0,
            owner_id: None,
            owner_pid: None,
            owner_state: None,
            producer: None,
            run_id: None,
            age_seconds: None,
            protection_reason: Some(reason.to_string()),
        }
    }

    pub(super) fn acquire_cleanup_lock(
        root: &Path,
        operation: &str,
    ) -> Result<RuntimeTempCleanupLock> {
        acquire_cleanup_lock_with_policy(
            root,
            operation,
            CLEANUP_LOCK_ATTEMPTS,
            CLEANUP_LOCK_STALE_AFTER,
        )
    }

    pub(super) fn acquire_cleanup_lock_with_policy(
        root: &Path,
        operation: &str,
        attempts: usize,
        stale_after: Duration,
    ) -> Result<RuntimeTempCleanupLock> {
        let path = root.join(CLEANUP_LOCK_DIR);
        let token = uuid::Uuid::new_v4().to_string();
        let lock = |pending| RuntimeTempCleanupLock {
            path: path.clone(),
            token: token.clone(),
            pending: RefCell::new(pending),
        };
        // A full filesystem cannot hold the lock yet; the first removal takes it.
        let deferred = || {
            lock(Some(cleanup_lock_owner(
                token.clone(),
                operation,
                stale_after,
            )))
        };
        fs::create_dir_all(root).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", root.display())),
            )
        })?;
        inode_free_lock::clear_interrupted_reclaim(root);
        for _ in 0..attempts {
            let _claim = match claim_cleanup_lock(root) {
                Ok(claim) => claim,
                Err(error) if error.is_storage_exhausted() => {
                    if fs::symlink_metadata(&path).is_err() {
                        return Ok(deferred());
                    }
                    if !inode_free_lock::reclaim_without_claim(root, &path, stale_after) {
                        std::thread::sleep(CLEANUP_LOCK_SLEEP);
                    }
                    continue;
                }
                Err(error) => {
                    return Err(Error::internal_unexpected(format!(
                        "claim runtime cleanup lock {}: {error}",
                        root.display()
                    )))
                }
            };
            match fs::create_dir(&path) {
                Ok(()) => {
                    let owner = cleanup_lock_owner(token.clone(), operation, stale_after);
                    if let Err(error) =
                        write_cleanup_lock_owner(&path.join(CLEANUP_LOCK_OWNER_FILE), &owner)
                    {
                        let _ = fs::remove_dir_all(&path);
                        if error.is_storage_exhausted() {
                            return Ok(deferred());
                        }
                        return Err(error);
                    }
                    return Ok(lock(None));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if cleanup_lock_is_abandoned(&path, stale_after) {
                        inode_free_lock::discard_abandoned_lock(root, &path);
                    } else {
                        drop(_claim);
                        std::thread::sleep(CLEANUP_LOCK_SLEEP);
                    }
                }
                Err(error) if crate::error::io_error_is_storage_exhausted(&error) => {
                    return Ok(deferred());
                }
                Err(error) => {
                    return Err(Error::internal_io(
                        error.to_string(),
                        Some(format!("acquire runtime cleanup lock {}", path.display())),
                    ));
                }
            }
        }
        Err(cleanup_lock_timeout(&path, stale_after))
    }

    pub(super) fn claim_cleanup_lock(root: &Path) -> Result<FsIndexLock> {
        #[cfg(test)]
        inode_free_lock::test_seam::check()?;
        FsIndexLock::acquire_in(root, CLEANUP_LOCK_CLAIM)
    }

    fn cleanup_lock_owner(
        token: String,
        operation: &str,
        stale_after: Duration,
    ) -> RuntimeTempCleanupLockOwner {
        let pid = std::process::id();
        let acquired_unix_ms = unix_time_ms();
        RuntimeTempCleanupLockOwner {
            schema: "homeboy/runtime-temp-cleanup-lock-owner/v1".to_string(),
            token,
            pid,
            linux_starttime_ticks: crate::process::linux_process_starttime_ticks(pid)
                .ok()
                .flatten(),
            process_start_identity: crate::process::process_start_identity(pid).ok().flatten(),
            operation: operation.to_string(),
            acquired_unix_ms,
            heartbeat_unix_ms: acquired_unix_ms,
            lease_deadline_unix_ms: acquired_unix_ms.saturating_add(stale_after.as_millis() as u64),
            progress: 0,
        }
    }

    /// Whether nothing holds the lock at `path` any more.
    ///
    /// An owner whose recorded process identity has demonstrably exited holds
    /// nothing: there is no process left to finish the operation or release the
    /// directory. Requiring its lease to *also* expire made the documented
    /// reclaim unreachable in the case it exists for. The lease is 300s but
    /// acquisition only retries for ~2s, so a dead owner's lock could never be
    /// reclaimed by any invocation — every run timed out and leaked another
    /// dead-owner lock on top of it, permanently blocking the category (#14221).
    ///
    /// The lease still governs the *unverifiable* case, where the identity can
    /// be neither confirmed live nor proven dead. There, expiry is the only
    /// evidence available. A lock without a readable owner is judged by mtime.
    pub(super) fn cleanup_lock_is_abandoned(path: &Path, stale_after: Duration) -> bool {
        let owner = fs::read_to_string(path.join(CLEANUP_LOCK_OWNER_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<RuntimeTempCleanupLockOwner>(&raw).ok());
        match owner {
            Some(owner) => {
                process_identity_is_stale(&owner)
                    || (process_identity_is_unverifiable(&owner)
                        && unix_time_ms().saturating_sub(owner.heartbeat_unix_ms)
                            > stale_after.as_millis() as u64)
            }
            None => fs::metadata(path)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age > stale_after),
        }
    }

    fn cleanup_lock_timeout(path: &Path, stale_after: Duration) -> Error {
        let now = unix_time_ms();
        let owner_path = path.join(CLEANUP_LOCK_OWNER_FILE);
        let owner = fs::read_to_string(&owner_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<RuntimeTempCleanupLockOwner>(&raw).ok());
        let identity_state = owner.as_ref().map(process_identity_state);
        let owner = owner.zip(identity_state).map(|(owner, identity_state)| {
            let lease_deadline_unix_ms = if owner.lease_deadline_unix_ms == 0 {
                owner
                    .heartbeat_unix_ms
                    .saturating_add(stale_after.as_millis() as u64)
            } else {
                owner.lease_deadline_unix_ms
            };
            serde_json::json!({
                "schema": owner.schema,
                "pid": owner.pid,
                "linux_starttime_ticks": owner.linux_starttime_ticks,
                "process_start_identity": owner.process_start_identity,
                "operation": owner.operation,
                "acquired_unix_ms": owner.acquired_unix_ms,
                "acquisition_age_ms": now.saturating_sub(owner.acquired_unix_ms),
                "heartbeat_unix_ms": owner.heartbeat_unix_ms,
                "heartbeat_age_ms": now.saturating_sub(owner.heartbeat_unix_ms),
                "lease_deadline_unix_ms": lease_deadline_unix_ms,
                "progress": owner.progress,
                "identity_state": format!("{identity_state:?}"),
            })
        });
        let retry_after_ms = owner
            .as_ref()
            .and_then(|owner| owner["lease_deadline_unix_ms"].as_u64())
            .map(|deadline| {
                deadline
                    .saturating_sub(now)
                    .max(CLEANUP_LOCK_SLEEP.as_millis() as u64)
            })
            .unwrap_or(stale_after.as_millis() as u64);
        let quoted_owner_path = crate::error::posix_quote_arg(&owner_path.display().to_string());
        let guidance = serde_json::json!({
            "lock_path": path,
            "owner": owner,
            "status_command": format!("cat {quoted_owner_path}"),
            "watch_command": format!("while :; do cat {quoted_owner_path}; sleep 1; done"),
            "retry_after_ms": retry_after_ms,
            "remediation": "Homeboy reclaims the lock automatically after its lease is stale and the recorded process identity has exited; do not delete the lock manually.",
        });
        let mut error = if identity_state == Some(crate::process::ProcessIdentityState::Live) {
            Error::cleanup_category_locked("runtime-temp cleanup")
        } else {
            Error::internal_unexpected(format!(
                "timed out acquiring runtime cleanup lock {}; diagnostics={guidance}",
                path.display()
            ))
        };
        error.details["runtime_cleanup_lock"] = guidance;
        error
    }

    pub(super) fn cleanup_lock_status(
        root: &Path,
        stale_after: Duration,
    ) -> Option<serde_json::Value> {
        let path = root.join(CLEANUP_LOCK_DIR);
        let owner: RuntimeTempCleanupLockOwner =
            serde_json::from_slice(&fs::read(path.join(CLEANUP_LOCK_OWNER_FILE)).ok()?).ok()?;
        let now = unix_time_ms();
        let deadline = if owner.lease_deadline_unix_ms == 0 {
            owner
                .heartbeat_unix_ms
                .saturating_add(stale_after.as_millis() as u64)
        } else {
            owner.lease_deadline_unix_ms
        };
        Some(serde_json::json!({
            "status": "busy",
            "lock_path": path,
            "owner": {
                "pid": owner.pid,
                "process_start_identity": owner.process_start_identity,
                "operation": owner.operation,
                "acquired_unix_ms": owner.acquired_unix_ms,
                "heartbeat_unix_ms": owner.heartbeat_unix_ms,
                "progress": owner.progress,
            },
            "retry_after_ms": deadline.saturating_sub(now).max(CLEANUP_LOCK_SLEEP.as_millis() as u64),
        }))
    }

    fn process_identity_state(
        owner: &RuntimeTempCleanupLockOwner,
    ) -> crate::process::ProcessIdentityState {
        crate::process::process_identity_state_with_start_identity(
            owner.pid,
            owner.linux_starttime_ticks,
            owner.process_start_identity.as_ref(),
        )
    }

    /// The recorded owner has provably exited, or the PID now belongs to a
    /// different process. Either way nothing is holding the lock.
    fn process_identity_is_stale(owner: &RuntimeTempCleanupLockOwner) -> bool {
        matches!(
            process_identity_state(owner),
            crate::process::ProcessIdentityState::Dead
                | crate::process::ProcessIdentityState::IdentityMismatch
        )
    }

    /// The owner's liveness cannot be determined — an unreadable `/proc` entry,
    /// an owner recorded on another host, or a platform without identity
    /// inspection. Lease expiry is the only evidence available for these, so
    /// they alone still have to wait out [`CLEANUP_LOCK_STALE_AFTER`].
    fn process_identity_is_unverifiable(owner: &RuntimeTempCleanupLockOwner) -> bool {
        matches!(
            process_identity_state(owner),
            crate::process::ProcessIdentityState::Unverifiable
        )
    }

    pub(super) fn unix_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub(super) fn write_cleanup_lock_owner(
        path: &Path,
        owner: &RuntimeTempCleanupLockOwner,
    ) -> Result<()> {
        let temporary = path.with_extension(format!("tmp-{}", owner.token));
        let raw = serde_json::to_vec(owner).map_err(|error| {
            Error::internal_json(error.to_string(), Some("runtime cleanup lock".to_string()))
        })?;
        #[cfg(test)]
        inode_free_lock::test_seam::check()?;
        fs::write(&temporary, raw).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            Error::internal_io(
                error.to_string(),
                Some("write runtime cleanup lock".to_string()),
            )
        })?;
        fs::rename(&temporary, path).map_err(|error| {
            let _ = fs::remove_file(temporary);
            Error::internal_io(
                error.to_string(),
                Some("replace runtime cleanup lock".to_string()),
            )
        })
    }

    pub(super) fn cleanup_runtime_tmp_entry(
        path: &Path,
        metadata: &fs::Metadata,
        cutoff: SystemTime,
        apply: bool,
        row: &mut RuntimeTempCleanupRow,
        output: &mut RuntimeTempCleanupOutput,
        lock: &RuntimeTempCleanupLock,
        remover: RuntimeTempEntryRemover,
    ) -> Result<bool> {
        if metadata.modified().is_ok_and(|modified| modified > cutoff) {
            row.reason = "entry is newer than retention cutoff".to_string();
            output.skipped_count += 1;
            return Ok(true);
        }

        let Some(storage) = path_storage_measure(path)? else {
            return Ok(false);
        };
        row.action = if apply { "removed" } else { "remove" }.to_string();
        row.reason = "runtime tmp entry is eligible".to_string();
        row.size_bytes = storage.logical_bytes;
        row.allocated_bytes = storage.allocated_bytes;
        output.planned_count += 1;
        output.totals.planned_size_bytes += row.size_bytes;
        output.planned_allocated_bytes += row.allocated_bytes;
        if apply {
            if metadata.is_dir() {
                match runtime_temp_pin_state(path) {
                    RuntimeTempPinState::Active(pid) => {
                        row.action = "skip".to_string();
                        row.reason = format!("runtime temp pin owner PID {pid} is running");
                        row.protection_reason = Some(row.reason.clone());
                        output.planned_count = output.planned_count.saturating_sub(1);
                        output.totals.planned_size_bytes = output
                            .totals
                            .planned_size_bytes
                            .saturating_sub(row.size_bytes);
                        output.planned_allocated_bytes = output
                            .planned_allocated_bytes
                            .saturating_sub(row.allocated_bytes);
                        output.skipped_count += 1;
                        return Ok(true);
                    }
                    RuntimeTempPinState::Malformed(reason) => {
                        row.action = "skip".to_string();
                        row.reason = reason;
                        row.protection_reason = Some(row.reason.clone());
                        output.planned_count = output.planned_count.saturating_sub(1);
                        output.totals.planned_size_bytes = output
                            .totals
                            .planned_size_bytes
                            .saturating_sub(row.size_bytes);
                        output.planned_allocated_bytes = output
                            .planned_allocated_bytes
                            .saturating_sub(row.allocated_bytes);
                        output.skipped_count += 1;
                        return Ok(true);
                    }
                    RuntimeTempPinState::Dead | RuntimeTempPinState::Absent => {}
                }
            }
            let available_before = filesystem_available_bytes(path);
            if let Err(error) = lock.remove_entry(path, metadata, remover) {
                record_removal_failure(row, path, &error);
                return Ok(true);
            }
            if !path.exists() {
                row.verified_reclaimed_bytes = verified_reclaimed_bytes(
                    available_before,
                    filesystem_available_bytes(path),
                    row.allocated_bytes,
                );
                output.removed_count += 1;
                output.totals.removed_size_bytes += row.size_bytes;
                output.removed_allocated_bytes += row.allocated_bytes;
                output.verified_reclaimed_bytes += row.verified_reclaimed_bytes;
            }
        }
        Ok(true)
    }

    pub(super) fn path_is_within_root(path: &Path, root: &Path) -> bool {
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return false;
        }
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let candidate = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        candidate.starts_with(root)
    }

    pub(super) fn remove_runtime_tmp_entry(
        path: &Path,
        metadata: &fs::Metadata,
    ) -> std::io::Result<()> {
        if !metadata.is_dir() {
            return fs::remove_file(path);
        }
        remove_runtime_tmp_contents(path, false)?;
        fs::remove_dir(path)
    }

    // Keep the owner record discoverable until all payload deletions succeed.
    // The inode-starved sweep also keeps the cleanup lock it wrote in the entry.
    pub(super) fn remove_runtime_tmp_contents(
        path: &Path,
        keep_cleanup_lock: bool,
    ) -> std::io::Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == RUN_OWNER_FILE || (keep_cleanup_lock && name == CLEANUP_LOCK_OWNER_FILE) {
                continue;
            }
            remove_runtime_tmp_child(&entry.path(), entry.file_type()?.is_dir())?;
        }
        let owner = path.join(RUN_OWNER_FILE);
        if let Some(metadata) = ignore_missing(fs::symlink_metadata(&owner))? {
            remove_runtime_tmp_child(&owner, metadata.is_dir())?;
        }
        Ok(())
    }

    fn remove_runtime_tmp_child(path: &Path, is_dir: bool) -> std::io::Result<()> {
        #[cfg(test)]
        if BLOCKED_REMOVAL.with(|blocked| {
            let mut blocked = blocked.borrow_mut();
            blocked.take_if(|entry| entry == path).is_some()
        }) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        ignore_missing(if is_dir {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        })?;
        Ok(())
    }

    #[cfg(test)]
    thread_local! {
        pub(super) static BLOCKED_REMOVAL: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    pub(super) fn record_removal_failure(
        row: &mut RuntimeTempCleanupRow,
        _: &Path,
        error: &std::io::Error,
    ) {
        row.action = "failed".to_string();
        row.reason = format!("{RUNTIME_TEMP_REMOVAL_FAILURE_REASON_PREFIX}{error}");
    }
}
use cleanup_support::*;

/// Names the host's runtime temp root for a process whose own data root an
/// isolating parent redirected.
///
/// An isolated home nested inside the host's runtime temp root is always too
/// deep for a socket-safe temp owner. This gives that process a short root on
/// the host's data volume without exposing any other host state.
pub const HOST_RUNTIME_TMPDIR_ENV: &str = "HOMEBOY_HOST_RUNTIME_TMPDIR";

/// The root to pass to an isolated child as [`HOST_RUNTIME_TMPDIR_ENV`]: this
/// process's own runtime temp root, or the one it inherited when its own is
/// already too deep. `None` when neither can host a socket-safe owner.
pub fn host_runtime_tmp_root() -> Option<PathBuf> {
    runtime_root()
        .ok()
        .filter(|root| root.is_absolute() && fits_socket_safe_owner(root))
        .or_else(inherited_host_runtime_root)
}

/// The active runtime-temp root, without creating it.
pub fn runtime_tmp_root() -> Result<PathBuf> {
    runtime_root()
}

/// Whether `path` is (or lies inside) a workload-scoped Homeboy temp owner.
///
/// Workload owners and their exported aliases live strictly below the runtime
/// temp root, the inherited host runtime temp root, or the invocation runtime
/// root, and are reclaimed when their
/// workload ends. The roots themselves are durable service-wide locations.
pub fn is_workload_scoped_temp_dir(path: &Path) -> bool {
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Compare both spellings: an alias may already be gone, and a root may sit
    // behind a symlink such as macOS `/tmp` -> `/private/tmp`.
    let candidates = [path.to_path_buf(), canonical(path)];
    [
        runtime_root().ok(),
        inherited_host_runtime_root(),
        crate::engine::invocation::invocation_runtime_root().ok(),
    ]
    .into_iter()
    .flatten()
    .flat_map(|root| [canonical(&root), root])
    .any(|root| {
        candidates
            .iter()
            .any(|candidate| candidate.starts_with(&root) && *candidate != root)
    })
}

/// The process temp directory, verified to exist.
///
/// A long-lived process can outlive the directory it inherited as `TMPDIR`.
/// Report that as a missing inherited temp parent instead of a generic IO
/// error from whichever allocation happens to hit it first.
pub fn process_temp_dir() -> Result<PathBuf> {
    let dir = env::temp_dir();
    if dir.is_dir() {
        return Ok(dir);
    }
    let mut error = Error::internal_io(
        format!("inherited temp directory {} does not exist", dir.display()),
        Some("process temp directory".to_string()),
    );
    error.details["classification"] = serde_json::json!("inherited_temp_parent_missing");
    error.details["temp_dir"] = serde_json::json!(dir.display().to_string());
    Err(error.with_hint(
        "This process inherited TMPDIR from a workload whose temp directory was reclaimed. Restart it (for the daemon: `homeboy daemon restart`) so it resolves a live temp directory.",
    ))
}

fn ensure_runtime_tmp_dir() -> Result<PathBuf> {
    let runtime_dir = runtime_root()?;
    fs::create_dir_all(&runtime_dir).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some("create homeboy runtime tmp directory".to_string()),
        )
    })?;
    let preflight = crate::capacity::preflight_capacity(
        &runtime_dir,
        "runtime temporary storage",
        crate::capacity::CapacityReserve::configured_for_path(&runtime_dir),
    );
    if preflight.is_exhausted() {
        match crate::cleanup::run_automatic_runtime_temp_retention(None) {
            Ok(output) if output.status == "busy" => {
                let mut exhausted = preflight.error().expect("exhausted preflight has an error");
                exhausted.details["runtime_cleanup"] = serde_json::json!({
                    "status": "busy",
                    "state_key": output.state_key,
                    "resume_command": output.resume_command,
                    "lock": runtime_temp_cleanup_lock_status(),
                });
                exhausted = exhausted.with_hint(
                    "Automatic runtime retention is busy. Retry after the reported cleanup lease deadline; Homeboy did not allocate new temporary storage.",
                );
                return Err(exhausted);
            }
            Ok(_) => {}
            Err(error) if error.details.get("runtime_cleanup_lock").is_some() => {
                let mut exhausted = preflight.error().expect("exhausted preflight has an error");
                exhausted.details["runtime_cleanup"] =
                    error.details["runtime_cleanup_lock"].clone();
                exhausted = exhausted.with_hint(
                    "Runtime cleanup is busy; retry after the reported lease deadline. Capacity remains exhausted, so Homeboy did not allocate new temporary storage.",
                );
                return Err(exhausted);
            }
            Err(error) => return Err(error),
        }
    }
    crate::capacity::preflight_capacity(
        &runtime_dir,
        "runtime temporary storage",
        crate::capacity::CapacityReserve::configured_for_path(&runtime_dir),
    )
    .into_result()?;
    Ok(runtime_dir)
}

/// Create a temporary directory under the runtime temp root.
///
/// Used by `RunDir::create()` for pipeline run directories and by
/// `git/release_download.rs` for ephemeral download artifacts.
pub fn runtime_temp_dir(prefix: &str) -> Result<PathBuf> {
    let path = ensure_runtime_tmp_dir()?.join(unique_name(prefix, ""));
    fs::create_dir_all(&path).map_err(|e| {
        Error::internal_io(e.to_string(), Some(format!("create temp dir {prefix}")))
    })?;
    Ok(path)
}

pub fn unique_name(prefix: &str, suffix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    format!("{prefix}-{}-{nanos}{suffix}", uuid::Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;

    fn failed_run(prefix: &str, payload_bytes: usize) -> PathBuf {
        let (path, pin) = managed_run_temp_dir(prefix).expect("managed run dir");
        fs::write(path.join("evidence.bin"), vec![b'x'; payload_bytes]).expect("write evidence");
        retain_failed_run_dir(&path);
        drop(pin);
        path
    }

    fn bounded_options<'a>(apply: bool, prefix: Option<&'a str>) -> RuntimeTempCleanupOptions<'a> {
        RuntimeTempCleanupOptions {
            apply,
            older_than_days: 7,
            managed_older_than_days: None,
            prefix,
            limit: 100,
            run_max_bytes: 1024 * 1024 * 1024,
            run_max_count: 100,
            cursor: None,
            deadline: None,
        }
    }

    fn owned_runtime_tmp_root() -> tempfile::TempDir {
        #[cfg(unix)]
        {
            tempfile::Builder::new()
                .prefix("hb-rt-")
                .tempdir_in("/tmp")
                .expect("owned runtime temp root")
        }
        #[cfg(not(unix))]
        {
            tempfile::tempdir().expect("owned runtime temp root")
        }
    }

    /// Pin `HOMEBOY_DATA_DIR` for one test so data-root resolution never
    /// depends on the ambient environment of the host running the suite.
    struct DataDirGuard(Option<String>);

    impl DataDirGuard {
        fn set(path: &Path) -> Self {
            let prior = env::var(paths::HOMEBOY_DATA_DIR_ENV).ok();
            env::set_var(paths::HOMEBOY_DATA_DIR_ENV, path);
            Self(prior)
        }
    }

    impl Drop for DataDirGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(prior) => env::set_var(paths::HOMEBOY_DATA_DIR_ENV, prior),
                None => env::remove_var(paths::HOMEBOY_DATA_DIR_ENV),
            }
        }
    }

    #[test]
    fn lab_gate_temp_reaper_removes_terminal_and_expired_dirs() {
        let root = tempfile::tempdir().unwrap();
        let terminal = seed_dead_owner_run(root.path(), "0123456789.t", "active");
        bind_run_dir_owner(&terminal, Some("terminal-job"), None).unwrap();
        let expired = seed_dead_owner_run(root.path(), "fedcba9876.t", "active");
        let mut owner = read_run_owner(&expired).unwrap();
        owner.created_at = (chrono::Utc::now() - chrono::Duration::hours(7)).to_rfc3339();
        write_run_owner(&expired, &owner).unwrap();
        let fresh = seed_dead_owner_run(root.path(), "abcdef0123.t", "active");
        let live = seed_dead_owner_run(root.path(), "1234567890.t", "active");
        let _pin = pin_runtime_temp_dir(&live).unwrap();
        let artifact = seed_dead_owner_run(root.path(), "0123456789.a", "active");
        reap_invocation_temp_dirs_in(root.path(), Duration::from_secs(6 * 3600), |id| {
            id == "terminal-job"
        });
        assert!(!terminal.exists());
        assert!(!expired.exists());
        assert!(fresh.exists());
        assert!(artifact.exists());
        reap_invocation_temp_dirs_in(root.path(), Duration::ZERO, |_| false);
        assert!(live.exists());
        assert!(!fresh.exists());
        assert!(!artifact.exists(), "its invocation is gone and it expired");
    }

    /// An invocation killed before teardown leaves its directories behind;
    /// only those with no live owner, and only Homeboy's names, are removed.
    #[cfg(unix)]
    #[test]
    fn stale_invocation_dirs_are_reaped_and_live_or_foreign_ones_survive() {
        with_isolated_home(|_| {
            let root = crate::engine::invocation::invocation_runtime_root().unwrap();
            let run_dir = crate::engine::run_dir::RunDir::create().unwrap();
            let live = crate::engine::invocation::InvocationGuard::acquire(
                &run_dir,
                &crate::engine::invocation::InvocationRequirements::default(),
            )
            .unwrap();
            let context = live.context();
            // The daemon cannot see the lease of an isolated invocation.
            fs::remove_dir_all(paths::homeboy().unwrap().join("invocation-leases")).unwrap();

            let dead_owner = seed_dead_owner_run(&runtime_root().unwrap(), "aaaaaaaaaa", "active");
            let dead_alias = root.join("aaaaaaaaaa.t");
            std::os::unix::fs::symlink(&dead_owner, &dead_alias).unwrap();
            let stale = [root.join("aaaaaaaaaa"), root.join("aaaaaaaaaa.a")];
            let foreign = [
                root.join("notes"),
                root.join("notes.a"),
                root.join("AAAAAAAAAA"),
            ];
            for dir in stale.iter().chain(&foreign) {
                fs::create_dir_all(dir.join("nested")).unwrap();
            }
            let foreign_file = root.join("bbbbbbbbbb");
            fs::write(&foreign_file, "not a directory").unwrap();

            reap_invocation_temp_dirs_in(&root, Duration::from_secs(3600), |_| false);
            assert!(stale.iter().all(|dir| dir.exists()), "still inside the TTL");

            reap_invocation_temp_dirs_in(&root, Duration::ZERO, |_| false);
            assert!(stale.iter().all(|dir| !dir.exists()));
            assert!(fs::symlink_metadata(&dead_alias).is_err());
            assert!(dead_owner.exists(), "runtime retention owns the target");
            assert!(foreign.iter().all(|dir| dir.exists()));
            assert!(foreign_file.exists());
            assert!(context.state_dir.exists());
            assert!(context.artifact_dir.exists());
            assert!(context.tmp_dir.exists());

            drop(live);
            assert!(!context.state_dir.exists());
            assert!(!context.artifact_dir.exists());
            assert!(fs::symlink_metadata(&context.tmp_dir).is_err());
            run_dir.cleanup();
        });
    }

    /// Put a completed run directory on disk: owner metadata, no pin, a dead
    /// owner PID.
    fn seed_dead_owner_run(root: &Path, name: &str, state: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(&path).expect("dead-owner run dir");
        let now = chrono::Utc::now().to_rfc3339();
        let owner = RuntimeRunOwner {
            schema: RUN_OWNER_SCHEMA.to_string(),
            owner_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: u32::MAX,
            linux_starttime_ticks: None,
            process_start_identity: None,
            run_id: None,
            invocation_ids: Vec::new(),
            state: state.to_string(),
            created_at: now.clone(),
            completed_at: Some(now),
            reason: None,
            producer: Some("dead_producer".to_string()),
            placement: None,
            allocation_prefix: None,
            scratch: None,
        };
        write_run_owner(&path, &owner).expect("dead owner record");
        fs::write(path.join("evidence.bin"), vec![b'x'; 64]).expect("dead-owner evidence");
        path
    }

    #[test]
    fn runtime_root_resolves_on_the_data_volume() {
        with_isolated_home(|home| {
            env::remove_var(runtime_tmpdir_env());
            let data = home.path().join("data-volume");
            let _data_guard = DataDirGuard::set(&data);

            assert_eq!(
                runtime_root().expect("runtime root"),
                data.join("runtime").join("tmp"),
                "new allocations must land on the volume HOMEBOY_DATA_DIR moves"
            );
        });
    }

    #[test]
    fn runtime_tmpdir_override_outranks_the_data_volume_default() {
        with_isolated_home(|home| {
            let pinned = home.path().join("pinned-runtime-tmp");
            env::set_var(runtime_tmpdir_env(), &pinned);
            let _data_guard = DataDirGuard::set(&home.path().join("data-volume"));

            assert_eq!(runtime_root().expect("runtime root"), pinned);
        });
    }

    #[test]
    fn runtime_temp_dir_honors_override() {
        with_isolated_home(|home| {
            let dir = home.path().join("pinned-runtime-tmp");
            env::set_var(runtime_tmpdir_env(), &dir);

            let path = runtime_temp_dir("homeboy-test-dir").expect("temp dir path");
            assert!(path.starts_with(&dir));
            assert!(path.is_dir());
        });
    }

    #[test]
    fn remote_shell_owner_protects_active_workload_and_reclaims_terminal_bytes() {
        with_isolated_home(|home| {
            let ready = home.path().join("ready");
            let ready_partial = home.path().join("ready.partial");
            let release = home.path().join("release");
            // Publish the readiness file with a rename so the test never reads it
            // between the shell creating it and writing the path into it.
            let command = format!(
                "mkdir -p \"$TMPDIR/compiler-target\" && printf target > \"$TMPDIR/compiler-target/object\" && printf '%s' \"$TMPDIR\" > {partial} && mv {partial} {ready} && n=0; while [ ! -f {release} ] && [ $n -lt 12000 ]; do sleep 0.01; n=$((n+1)); done",
                partial = crate::error::posix_quote_arg(&ready_partial.display().to_string()),
                ready = crate::error::posix_quote_arg(&ready.display().to_string()),
                release = crate::error::posix_quote_arg(&release.display().to_string()),
            );
            let wrapper = RuntimeTempOwner::remote_shell_command(
                &command,
                "runner_execution",
                Some("diagnostic-ssh-run-1"),
            );
            // The alias lives in this test's own invocation runtime root, not
            // the host-wide `/tmp/hb-<uid>` every other process shares.
            let invocation_root = crate::engine::invocation::invocation_runtime_root()
                .expect("invocation runtime root");
            let mut child = std::process::Command::new("sh")
                .args(["-c", &wrapper])
                .env(runtime_tmpdir_env(), runtime_root().expect("runtime root"))
                .env(
                    crate::engine::invocation::HOMEBOY_INVOCATION_RUNTIME_DIR_ENV,
                    &invocation_root,
                )
                .spawn()
                .expect("launch representative remote shell workload");

            for _ in 0..3_000 {
                if ready.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let exported_path =
                PathBuf::from(fs::read_to_string(&ready).expect("remote workload temp path"));
            let path = fs::canonicalize(&exported_path).expect("durable remote workload temp path");
            assert_ne!(exported_path, path);
            assert!(exported_path.starts_with(&invocation_root));

            let mut options = bounded_options(true, Some("homeboy-runner-tmp"));
            options.managed_older_than_days = Some(0);
            let active = cleanup_runtime_tmp_bounded(options).expect("active cleanup");
            let active_row = active
                .rows
                .iter()
                .find(|row| row.path == path.display().to_string())
                .expect("active remote workload row");
            assert_eq!(active_row.producer.as_deref(), Some("runner_execution"));
            assert_eq!(active_row.run_id.as_deref(), Some("diagnostic-ssh-run-1"));
            assert!(active_row.reason.contains("pin owner PID"));
            assert_eq!(active.removed_count, 0);

            fs::write(&release, []).expect("release remote workload");
            assert!(child.wait().expect("wait remote workload").success());
            assert!(!exported_path.exists());

            let terminal = cleanup_runtime_tmp_bounded(options).expect("terminal cleanup");
            assert_eq!(terminal.removed_count, 1);
            assert!(!path.exists());
        });
    }

    #[test]
    fn cleanup_runtime_tmp_plans_and_removes_old_entries() {
        with_isolated_home(|_| {
            let prefix = "homeboy-cleanup-test";
            let stale = runtime_temp_dir(prefix).expect("temp dir");
            fs::write(stale.join("trace.json"), b"trace").expect("write trace");

            let dry = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
                older_than_days: 0,
                ..bounded_options(false, Some(prefix))
            })
            .expect("dry-run");
            assert!(dry.dry_run);
            assert_eq!(dry.planned_count, 1);
            assert!(stale.exists());

            let applied = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
                older_than_days: 0,
                ..bounded_options(true, Some(prefix))
            })
            .expect("apply");
            assert!(!applied.dry_run);
            assert_eq!(applied.removed_count, 1);
            assert!(!stale.exists());
        });
    }

    #[test]
    fn cleanup_runtime_tmp_reports_removal_failure_and_continues() {
        with_isolated_home(|_| {
            let blocked = runtime_temp_dir("homeboy-removal-failure-a").expect("blocked entry");
            fs::write(blocked.join("evidence"), b"retain me").expect("blocked evidence");
            let removable = runtime_temp_dir("homeboy-removal-failure-b").expect("removable entry");
            fs::write(removable.join("evidence"), b"remove me").expect("removable evidence");

            let mut options = bounded_options(true, Some("homeboy-removal-failure"));
            options.older_than_days = 0;
            let output = cleanup_runtime_tmp_bounded_with_remover(options, |path, metadata| {
                if path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with("homeboy-removal-failure-a")
                }) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected deterministic removal failure",
                    ));
                }
                remove_runtime_tmp_entry(path, metadata)
            })
            .expect("partial cleanup succeeds");

            assert_eq!(output.planned_count, 2);
            assert_eq!(output.removed_count, 1);
            assert!(blocked.exists());
            assert!(!removable.exists());
            let failed = output
                .rows
                .iter()
                .find(|row| row.path == blocked.display().to_string())
                .expect("failed row");
            assert_eq!(failed.action, "failed");
            assert!(failed
                .reason
                .contains("injected deterministic removal failure"));
            assert_eq!(failed.protection_reason, None);
            fs::remove_dir_all(&blocked).expect("remove retained fixture before serialization");
            let serialized = serde_json::to_value(failed).expect("serialize failed row");
            assert_eq!(
                serialized["failure"]["candidate_path"],
                blocked.display().to_string()
            );
            assert!(serialized["failure"]["os_error"]
                .as_str()
                .is_some_and(|error| error.contains("injected deterministic removal failure")));
            assert_eq!(serialized["reason"], failed.reason);
            assert!(serialized["failure"].get("details").is_none());
        });
    }

    #[test]
    fn managed_age_override_preserves_unmanaged_and_active_entries() {
        with_isolated_home(|_| {
            let failed = failed_run("managed-failed", 16);
            let unmanaged = runtime_temp_dir("unmanaged").expect("unmanaged temp dir");
            fs::write(unmanaged.join("payload"), b"unknown owner").expect("unmanaged payload");
            let (active, pin) = managed_run_temp_dir("managed-active").expect("active run dir");

            let mut options = bounded_options(false, None);
            options.managed_older_than_days = Some(0);
            let dry = cleanup_runtime_tmp_bounded(options).expect("dry-run");

            assert_eq!(dry.older_than_days, 7);
            assert_eq!(dry.managed_older_than_days, 0);
            assert_eq!(
                dry.rows
                    .iter()
                    .find(|row| row.path == failed.display().to_string())
                    .map(|row| row.action.as_str()),
                Some("remove")
            );
            assert!(dry
                .rows
                .iter()
                .find(|row| row.path == active.display().to_string())
                .is_some_and(|row| row
                    .protection_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("running"))));
            assert!(dry
                .rows
                .iter()
                .find(|row| row.path == unmanaged.display().to_string())
                .is_some_and(|row| row.reason == "entry is newer than retention cutoff"));

            options.apply = true;
            let applied = cleanup_runtime_tmp_bounded(options).expect("apply");
            assert_eq!(applied.removed_count, 1);
            assert!(!failed.exists());
            assert!(active.exists());
            assert!(unmanaged.exists());

            drop(pin);
            fs::remove_dir_all(active).expect("remove active fixture");
        });
    }

    #[test]
    fn cleanup_runtime_tmp_reclaims_dead_owner_pin() {
        with_isolated_home(|_| {
            let stale = runtime_temp_dir("deploy-download").expect("runtime directory");
            std::fs::write(
                stale.join(RUNTIME_TEMP_PIN_FILE),
                format!("{RUNTIME_TEMP_PIN_SCHEMA_LINE}\nowner_pid=4294967295\n"),
            )
            .expect("dead owner pin");

            let output = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
                older_than_days: 0,
                limit: 10,
                ..bounded_options(true, Some("deploy-download"))
            })
            .expect("reclaim stale pin");
            assert_eq!(output.removed_count, 1);
            assert!(!stale.exists());
        });
    }

    #[test]
    fn cleanup_runtime_tmp_skips_malformed_pin_with_remediation() {
        with_isolated_home(|_| {
            let directory = runtime_temp_dir("deploy-download").expect("runtime directory");
            std::fs::write(directory.join(RUNTIME_TEMP_PIN_FILE), "not a pin\n")
                .expect("malformed pin");

            let output = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
                older_than_days: 0,
                limit: 10,
                ..bounded_options(true, Some("deploy-download"))
            })
            .expect("inspect malformed pin");
            assert_eq!(output.removed_count, 0);
            assert_eq!(output.skipped_count, 1);
            assert!(output.rows[0].reason.contains("unrecognized contract"));
            assert!(output.rows[0]
                .reason
                .contains("after verifying no active owner"));
            assert!(directory.exists());
        });
    }

    #[test]
    fn failed_run_evidence_is_retained_with_owner_diagnostics() {
        with_isolated_home(|_| {
            let path = failed_run("homeboy-run-retained", 32);

            let output = cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-run")))
                .expect("cleanup");

            assert_eq!(output.removed_count, 0);
            assert_eq!(output.skipped_count, 1);
            assert_eq!(output.rows[0].owner_state.as_deref(), Some("failed"));
            assert!(output.rows[0].owner_id.is_some());
            assert!(output.rows[0].owner_pid.is_some());
            assert!(output.rows[0].age_seconds.is_some());
            assert_eq!(
                output.rows[0].protection_reason.as_deref(),
                Some("failed run evidence is within bounded retention")
            );
            assert!(path.exists());
        });
    }

    #[test]
    fn active_run_and_artifact_promotion_are_protected_until_release() {
        with_isolated_home(|_| {
            let (path, pin) = managed_run_temp_dir("homeboy-run-promotion").expect("managed run");
            fs::write(path.join("artifact.json"), b"promote me").expect("artifact");
            let mut options = bounded_options(true, Some("homeboy-run"));
            options.older_than_days = 0;
            options.run_max_bytes = 0;
            options.run_max_count = 0;

            let protected = cleanup_runtime_tmp_bounded(options).expect("protected cleanup");
            assert_eq!(protected.removed_count, 0);
            assert!(protected.rows[0]
                .protection_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("owner PID")));
            assert_eq!(
                fs::read(path.join("artifact.json")).expect("artifact remains"),
                b"promote me"
            );

            mark_run_dir_succeeded(&path);
            drop(pin);
            let removed = cleanup_runtime_tmp_bounded(options).expect("released cleanup");
            assert_eq!(removed.removed_count, 1);
            assert!(!path.exists());
        });
    }

    #[test]
    fn cleanup_cannot_touch_a_sentinel_outside_registered_roots() {
        with_isolated_home(|home| {
            let unregistered = home.path().join("unregistered-root");
            fs::create_dir_all(&unregistered).expect("unregistered root");
            let sentinel = seed_dead_owner_run(&unregistered, "homeboy-run-outside-1", "failed");
            let inside = failed_run("homeboy-run-inside", 16);

            let active = runtime_root().expect("runtime root");
            let invocation = crate::engine::invocation::invocation_runtime_root()
                .expect("invocation runtime root");
            assert_ne!(unregistered, active);
            assert_ne!(unregistered, invocation);

            let mut options = bounded_options(true, None);
            options.managed_older_than_days = Some(0);
            let applied = cleanup_runtime_tmp_bounded(options).expect("apply");

            assert_eq!(applied.removed_count, 1);
            assert!(!inside.exists());
            assert!(
                sentinel.exists(),
                "cleanup must not touch a sentinel outside registered roots"
            );
            assert_eq!(
                fs::read(sentinel.join("evidence.bin")).expect("sentinel evidence"),
                vec![b'x'; 64]
            );
            assert!(applied
                .rows
                .iter()
                .all(|row| row.path != sentinel.display().to_string()));
        });
    }

    mod retention_tests;
}
