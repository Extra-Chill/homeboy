use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use homeboy_engine_primitives::content_hash;
use homeboy_engine_primitives::shell::quote_path;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Error, Result};

pub(super) mod gate_pool;
pub use gate_pool::acquire_gate_cargo_target;

pub const HOMEBOY_CARGO_TARGET_ROOT_ENV: &str = "HOMEBOY_CARGO_TARGET_ROOT";
const LOCK_FILE: &str = ".homeboy-lock";
const LEASE_FILE: &str = ".homeboy-lease";
const OWNER_FILE: &str = ".homeboy-owner";
const LAST_USED_FILE: &str = ".homeboy-last-used-ms";
const CACHE_CURRENT: &str = ".homeboy-cache-current";
const CACHE_STAGING_PREFIX: &str = ".homeboy-cache-staging-";
const SEED_MARKER_FILE: &str = ".homeboy-seeded-at-ms";
const EXPLICIT_TARGET_FILE: &str = ".homeboy-explicit-cargo-target.json";
const CALLER_OWNED_EXPLICIT_TARGET: &str = "caller-owned explicit Cargo target";
const MTIME_FALLBACK: &str = "mtime_fallback";
const CARGO_TARGET_LEASE_WAIT: Duration = Duration::from_secs(30);
const CARGO_TARGET_LEASE_POLL: Duration = Duration::from_millis(25);
static ISOLATED_TARGET_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct CargoTargetCleanupOptions {
    pub root: Option<PathBuf>,
    pub apply: bool,
    pub older_than: Duration,
    pub lease_ttl: Duration,
    pub max_bytes: u64,
    pub limit: usize,
    pub cursor: Option<String>,
    pub now: SystemTime,
    /// Cooperative deadline checked between stores. A current store's safe
    /// revalidation/removal is never interrupted mid-mutation.
    pub deadline: Option<SystemTime>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CargoTargetCleanupOutput {
    pub command: &'static str,
    pub mode: &'static str,
    pub root: String,
    pub storage: CargoTargetStorageStatus,
    pub inventory_bytes: u64,
    pub inventory_count: usize,
    pub inspected_count: usize,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub reclaimed_bytes: u64,
    pub continuation_required: bool,
    pub time_budget_exhausted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub retained_by_reason: BTreeMap<String, usize>,
    pub candidates: Vec<CargoTargetStore>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CargoTargetStore {
    pub path: String,
    pub owner: Option<String>,
    pub size_bytes: u64,
    pub last_used_unix_ms: u64,
    pub reasons: Vec<String>,
}

impl CargoTargetStore {
    fn uses_mtime_fallback(&self) -> bool {
        self.reasons.iter().any(|reason| reason == MTIME_FALLBACK)
    }

    fn age_expired(&self) -> bool {
        self.reasons.iter().any(|reason| reason == "age_expired")
    }
}

/// Lifecycle state stays under Homeboy's managed root, so an explicit caller
/// target never needs Homeboy sidecars or becomes eligible for removal.
#[derive(Debug, Serialize, Deserialize)]
struct ExplicitCargoTargetRecord {
    path: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CargoTargetStorageStatus {
    pub root: String,
    pub filesystem: String,
    pub available_bytes: u64,
    pub available_inodes: u64,
    pub reserve_bytes: u64,
    pub reserve_inodes: u64,
    pub managed_bytes: u64,
    pub protected_bytes: u64,
    pub cleanup_command: String,
}

/// A live, shared Cargo target-store lease. The shared advisory lock makes the
/// producer and cleaner mutually exclusive; sidecars preserve ownership and
/// liveness evidence for inventory after the producer exits.
pub struct SharedCargoTargetLease {
    target_dir: PathBuf,
    lock: File,
}

/// The Cargo target selected for a managed child process. Holding this value
/// keeps a shared-store lease alive until that child exits.
pub struct ManagedCargoTarget {
    target_dir: PathBuf,
    resolution: &'static str,
    owner: String,
    /// A worktree-private store (see `acquire_managed_cargo_target_for_compatibility`)
    /// promotes artifacts it produced back to this base store on release, so
    /// the next worktree provisioned for the same repository identity seeds
    /// warmer.
    promote_to: Option<PathBuf>,
    // Dropped before the slot lease, including during unwinding.
    gate_source: Option<gate_pool::SourceCheckout>,
    _lease: Option<SharedCargoTargetLease>,
    _source_lock: Option<File>,
}

/// The complete, non-secret compatibility surface used to select a shared
/// Cargo target. Callers must collect this from the environment they pass to
/// the child, rather than from Homeboy's ambient process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoTargetCompatibility {
    identity: String,
}

impl CargoTargetCompatibility {
    pub fn identity(&self) -> &str {
        &self.identity
    }
}

impl ManagedCargoTarget {
    pub fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    pub fn resolution(&self) -> &'static str {
        self.resolution
    }

    /// Confirm reusable timestamps after the gate process tree has finished,
    /// regardless of verdict, if the source inputs are unchanged. Always restore
    /// the checkout, even when the gate was interrupted or confirmation failed.
    pub fn finish_gate_sources(&mut self, completed: bool) -> Result<()> {
        if let Some(source) = &mut self.gate_source {
            let confirmation = if completed {
                gate_pool::confirm(
                    source.source(),
                    source.source().parent().expect("gate slot"),
                )
            } else {
                Ok(())
            };
            source
                .restore()
                .map_err(|error| io_error(error, "restore gate source"))?;
            confirmation?;
        }
        Ok(())
    }

    pub fn gate_source_dir(&self) -> Option<&Path> {
        self.gate_source
            .as_ref()
            .map(gate_pool::SourceCheckout::source)
    }

    pub fn evidence(&self) -> homeboy_engine_primitives::cargo_target::CargoTargetEvidence {
        homeboy_engine_primitives::cargo_target::CargoTargetEvidence {
            path: self.target_dir.to_string_lossy().to_string(),
            resolution: self.resolution.to_string(),
            owner: self.owner.clone(),
        }
    }

    /// A leased directory for gate-private tooling inputs that must keep a
    /// stable absolute path across invocations (Cargo fingerprints it).
    pub fn gate_tooling_dir(&self) -> Option<PathBuf> {
        let lease = self
            ._lease
            .as_ref()
            .filter(|_| self.resolution == "pooled")?;
        Some(lease.target_dir().join("tooling"))
    }

    pub fn store_identity(&self) -> Option<String> {
        self._lease
            .as_ref()?
            .target_dir()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }

    pub fn size_bytes(&self) -> Result<u64> {
        if self.resolution == "pooled" {
            return super::path_usage::measure_path(
                &self.target_dir,
                super::path_usage::PathUsageOptions {
                    dedupe_hard_links: true,
                    ..Default::default()
                },
            )
            .map(|result| result.usage.allocated_bytes);
        }
        path_size(&self.target_dir)
    }

    /// Measure output before eviction for growth evidence. Only an exclusive
    /// gate pool lease may trim incremental state, after the child tree exits.
    pub fn measure_finished_gate(&self, can_trim: bool) -> Option<u64> {
        let Some(lease) = self
            ._lease
            .as_ref()
            .filter(|_| self.resolution == "pooled" && can_trim)
        else {
            return self.size_bytes().ok();
        };
        let share = crate::defaults::load_config()
            .retention
            .shared_store_max_bytes
            / (gate_pool::POOL_SLOTS as u64 + 1);
        // The lease sidecar was written before Cargo started. Use a filesystem
        // timestamp from the same slot rather than comparing to wall time.
        let since = fs::metadata(lease.target_dir().join(LEASE_FILE))
            .and_then(|metadata| metadata.modified());
        if let Err(error) = &since {
            crate::log_status!(
                "cargo",
                "Gate pool trim skipped: read lease timestamp: {error}"
            );
        }
        match gate_pool::incremental::measure_and_trim(&self.target_dir, since.ok(), share) {
            Ok((bytes, trim)) => {
                if let Err(error) = trim {
                    crate::log_status!("cargo", "Gate pool trim stopped: {}", error.message);
                }
                Some(bytes)
            }
            Err(error) => {
                crate::log_status!("cargo", "Gate pool trim skipped: {}", error.message);
                None
            }
        }
    }

    /// Publish this completed run's cache projection. Build callers invoke this
    /// explicitly so I/O failures remain visible to the owning workflow. Lock
    /// contention only skips the warmth hand-off: publication is an
    /// optimization and must not discard the finished run's result.
    pub fn publish(&mut self) -> Result<()> {
        self.publish_until(Instant::now() + CARGO_TARGET_LEASE_WAIT)
    }

    fn publish_until(&mut self, deadline: Instant) -> Result<()> {
        let Some(base_dir) = self.promote_to.take() else {
            return Ok(());
        };
        optional_cargo_cache_transfer(
            "publication skipped; the next run starts from the current cache",
            || publish_cargo_cache(&self.target_dir, &base_dir, deadline),
        )
    }
}

impl Drop for ManagedCargoTarget {
    fn drop(&mut self) {
        // Warmth hand-off is best effort; explicit publication reports failures.
        let _ = self.publish();
    }
}

impl SharedCargoTargetLease {
    pub fn target_dir(&self) -> &Path {
        &self.target_dir
    }
}

impl Drop for SharedCargoTargetLease {
    fn drop(&mut self) {
        // A provider attempt, its retry, and controller gates can all hold a
        // shared lease. Only the final holder may clear liveness; otherwise a
        // cleaner can reclaim an actively compiling target between phases.
        // Upgrade the existing handle before unlocking: a concurrent fork may
        // inherit it, so reopening after unlock can mistake that child for a
        // live holder and leave a fresh lease behind.
        if matches!(self.lock.try_lock_exclusive(), Ok(true)) {
            let _ = fs::remove_file(self.target_dir.join(LEASE_FILE));
            let _ = write_last_used(&self.target_dir, SystemTime::now());
        }
        let _ = FileExt::unlock(&self.lock);
    }
}

/// Resolve Cargo output for managed execution.
///
/// Managed children always receive a leased target of their own. In particular,
/// an inherited or declared `CARGO_TARGET_DIR` cannot make concurrent managed
/// work write into the same Cargo directory. The shared store is only a warm
/// artifact cache, not a build destination.
pub fn acquire_managed_cargo_target(
    owner: &str,
    source_path: &Path,
    explicit_target: Option<&str>,
) -> Result<ManagedCargoTarget> {
    acquire_managed_cargo_target_with_compatibility(owner, source_path, explicit_target, &[])
}

/// Acquire a fresh, leased target for a single managed run. This prevents a
/// mutable checkout's local output from becoming part of the build lifecycle.
pub fn acquire_isolated_cargo_target(
    owner: &str,
    source_path: &Path,
    explicit_target: Option<&str>,
) -> Result<ManagedCargoTarget> {
    // A caller-owned explicit target stays the caller's, so isolation applies
    // only to the shared managed root this function otherwise leases.
    if let Some(target) = explicit_target.filter(|target| !target.trim().is_empty()) {
        return acquire_explicit_cargo_target(owner, source_path, target);
    }
    let root = shared_cargo_target_root()?;
    admit_shared_cargo_target(&root)?;
    let sequence = ISOLATED_TARGET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let lease = acquire_shared_cargo_target_in(
        &root,
        &format!("{owner}:run:{}:{started}:{sequence}", std::process::id()),
        SystemTime::now(),
    )?;
    retain_recent_shared_cargo_targets(&root, &[lease.target_dir()]);
    Ok(ManagedCargoTarget {
        target_dir: lease.target_dir().to_path_buf(),
        resolution: "isolated",
        owner: owner.to_string(),
        promote_to: None,
        gate_source: None,
        _lease: Some(lease),
        _source_lock: None,
    })
}

/// Acquire a target store whose identity is bound to the repository and the
/// declared build compatibility surface.  Cargo still owns fine-grained crate
/// fingerprints inside this directory; this boundary prevents unrelated build
/// universes from sharing the directory at all.
pub fn acquire_managed_cargo_target_with_compatibility(
    owner: &str,
    source_path: &Path,
    explicit_target: Option<&str>,
    declared_environment: &[(&str, &str)],
) -> Result<ManagedCargoTarget> {
    let compatibility = cargo_target_compatibility(source_path, declared_environment);
    acquire_managed_cargo_target_for_compatibility(
        owner,
        source_path,
        explicit_target,
        &compatibility,
    )
}

/// Acquire a target using compatibility collected from the exact child
/// environment. Compatibility selects the shared warm cache used to seed each
/// run-private store.
pub fn acquire_managed_cargo_target_for_environment(
    owner: &str,
    source_path: &Path,
    explicit_target: Option<&str>,
    environment: &BTreeMap<String, String>,
) -> Result<ManagedCargoTarget> {
    let declared = environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    acquire_managed_cargo_target_with_compatibility(owner, source_path, explicit_target, &declared)
}

/// Acquire a run-private Cargo target seeded from the shared,
/// repository-identity-keyed base store.
///
/// Every worktree compatible with a given repository identity used to
/// receive the *same* physical target directory: correct for warmth, but
/// concurrent worktrees compiling into one directory serialize behind
/// Cargo's own build lock (Cargo issue #6412), so N agents verifying in
/// parallel cost roughly one build's wall time each, one at a time, rather
/// than running concurrently.
///
/// Instead, each managed run gets its own physical store. A worktree-local
/// store is not enough: direct gates and controller recovery can overlap in
/// one checkout, and Cargo would serialize those builds behind its target lock.
/// A freshly created store is seeded from a copy-only projection of immutable
/// artifacts. Cargo's locks and state are excluded, so neither seeding nor
/// promotion shares a mutable inode with an active build. Releasing it promotes
/// its new immutable artifacts back to base, so later runs still start warm.
fn acquire_managed_cargo_target_for_compatibility(
    owner: &str,
    source_path: &Path,
    explicit_target: Option<&str>,
    compatibility: &CargoTargetCompatibility,
) -> Result<ManagedCargoTarget> {
    if let Some(target) = explicit_target.filter(|target| !target.trim().is_empty()) {
        return acquire_explicit_cargo_target(owner, source_path, target);
    }

    let root = shared_cargo_target_root()?;
    admit_shared_cargo_target(&root).map_err(|error| {
        let identity = format!("{owner}:{}", compatibility.identity());
        let target = shared_store_dir(&root, &identity);
        with_cargo_lease_io_context(error, &target, &target.join(LOCK_FILE), &identity)
    })?;
    let target = acquire_managed_cargo_target_for_compatibility_in(
        &root,
        owner,
        source_path,
        compatibility,
    )?;
    // The run-private store is leased; its base store seeds it now and
    // receives its promotion on release, so both are current.
    let mut current = vec![target.target_dir()];
    current.extend(target.promote_to.as_deref());
    retain_recent_shared_cargo_targets(&root, &current);
    Ok(target)
}

fn acquire_managed_cargo_target_for_compatibility_in(
    root: &Path,
    owner: &str,
    _source_path: &Path,
    compatibility: &CargoTargetCompatibility,
) -> Result<ManagedCargoTarget> {
    acquire_managed_cargo_target_for_compatibility_in_until(
        root,
        owner,
        _source_path,
        compatibility,
        Instant::now() + CARGO_TARGET_LEASE_WAIT,
    )
}

fn acquire_managed_cargo_target_for_compatibility_in_until(
    root: &Path,
    owner: &str,
    _source_path: &Path,
    compatibility: &CargoTargetCompatibility,
    seed_deadline: Instant,
) -> Result<ManagedCargoTarget> {
    let base_owner = format!("{owner}:{}", compatibility.identity());
    let base_dir = shared_store_dir(&root, &base_owner);
    let sequence = ISOLATED_TARGET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let run_owner = format!(
        "{base_owner}:run:{}:{started}:{sequence}",
        std::process::id()
    );
    let lease = acquire_shared_cargo_target_in(&root, &run_owner, SystemTime::now())?;
    optional_cargo_cache_transfer("seed skipped; using cold private target", || {
        // Touch base liveness, then release it: nothing compiles there.
        drop(acquire_shared_cargo_target_in_until(
            root,
            &base_owner,
            SystemTime::now(),
            seed_deadline,
            || false,
        )?);
        seed_worktree_cargo_target_until(&base_dir, lease.target_dir(), Some(seed_deadline))
            .map_err(|error| {
                with_cargo_lease_io_context(
                    error,
                    &base_dir,
                    &base_dir.join(LOCK_FILE),
                    &base_owner,
                )
            })
    })?;

    Ok(ManagedCargoTarget {
        target_dir: lease.target_dir().to_path_buf(),
        resolution: "isolated",
        owner: owner.to_string(),
        promote_to: Some(base_dir),
        gate_source: None,
        _lease: Some(lease),
        _source_lock: None,
    })
}

/// Seed a freshly created run-private Cargo target from the shared base store.
#[cfg(test)]
fn seed_worktree_cargo_target(base_dir: &Path, private_dir: &Path) -> Result<()> {
    seed_worktree_cargo_target_until(base_dir, private_dir, None)
}

/// Warm-cache seeding and publication are optimizations: lock contention
/// skips the transfer, real I/O errors still fail.
fn optional_cargo_cache_transfer(
    skipped: &str,
    operation: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match operation() {
        Err(error) if error.details["reason"] == "deadline_exhausted" => {
            crate::log_status!("cargo", "Warm Cargo cache {}: {}", skipped, error);
            Ok(())
        }
        result => result,
    }
}

fn seed_worktree_cargo_target_until(
    base_dir: &Path,
    private_dir: &Path,
    deadline: Option<Instant>,
) -> Result<()> {
    homeboy_engine_primitives::phase_timing::PhaseTimer::current().time::<_, crate::Error>(
        "cargo_target.seed",
        || {
            optional_cargo_cache_transfer("seed skipped; using cold private target", || {
                if base_dir.exists() {
                    with_base_store_publication_lock(
                        base_dir,
                        "warm-cache-seed",
                        false,
                        deadline,
                        || {
                            copy_cargo_cache(
                                &cache_projection(base_dir),
                                private_dir,
                                CacheTransfer::Copy,
                            )
                        },
                    )?;
                }
                Ok(())
            })
        },
    )
}

fn shared_store_dir(root: &Path, owner: &str) -> PathBuf {
    root.join(format!(
        "homeboy-{}",
        content_hash::sha256_hex(owner.as_bytes())
    ))
}

/// Homeboy's own store-lifecycle sidecars. These describe the store, not
/// Cargo's output, and must never be seeded or promoted between stores.
fn is_lifecycle_sidecar(name: &std::ffi::OsStr) -> bool {
    name == LOCK_FILE
        || name == ".homeboy-candidate-source-time" // sidecar from legacy gate targets
        || name == gate_pool::SOURCE_STAMP
        || name == gate_pool::PENDING_STAMP
        || name == LEASE_FILE
        || name == OWNER_FILE
        || name == LAST_USED_FILE
        || name == CACHE_CURRENT
        || name
            .to_str()
            .is_some_and(|name| name.starts_with(CACHE_STAGING_PREFIX))
        || name == SEED_MARKER_FILE
        || name == EXPLICIT_TARGET_FILE
}

/// Resolve the projection while holding a shared or exclusive publication lock.
fn cache_projection(base_dir: &Path) -> PathBuf {
    let current = base_dir.join(CACHE_CURRENT);
    if current.exists() {
        current
    } else {
        base_dir.to_path_buf()
    }
}

/// Materialize a complete cache projection before it becomes reachable by a
/// reader. The base directory remains a lifecycle/lock container; its current
/// cache is a separately published directory.
fn publish_cargo_cache(from: &Path, base_dir: &Path, deadline: Instant) -> Result<()> {
    homeboy_engine_primitives::phase_timing::PhaseTimer::current().time::<_, crate::Error>(
        "cargo_target.publish",
        || {
            fs::create_dir_all(base_dir)
                .map_err(|error| io_error(error, "create Cargo cache base store"))?;
            let sequence = ISOLATED_TARGET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let staging = base_dir.join(format!(
                "{CACHE_STAGING_PREFIX}{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&staging)
                .map_err(|error| io_error(error, "create Cargo cache publication staging"))?;
            let result = (|| {
                loop {
                    // Pin the snapshot while linking; retry outside the exclusive lock
                    // if another publisher swaps it before us, preserving both runs.
                    #[cfg(unix)]
                    use std::os::unix::fs::MetadataExt;
                    let snapshot = with_base_store_publication_lock(
                        base_dir,
                        "warm-cache-snapshot",
                        false,
                        Some(deadline),
                        || {
                            copy_cargo_cache(
                                &cache_projection(base_dir),
                                &staging,
                                CacheTransfer::Link,
                            )?;
                            Ok(fs::metadata(base_dir.join(CACHE_CURRENT)).ok())
                        },
                    )?;
                    copy_cargo_cache(from, &staging, CacheTransfer::Replace)?;
                    let previous = staging.with_extension("previous");
                    let swapped = with_base_store_publication_lock(
                        base_dir,
                        "warm-cache-publication",
                        true,
                        Some(deadline),
                        || {
                            let current = fs::metadata(base_dir.join(CACHE_CURRENT)).ok();
                            #[cfg(unix)]
                            let unchanged = current.as_ref().map(|m| (m.dev(), m.ino()))
                                == snapshot.as_ref().map(|m| (m.dev(), m.ino()));
                            #[cfg(not(unix))]
                            let unchanged = current.and_then(|m| m.created().ok())
                                == snapshot.and_then(|m| m.created().ok());
                            if !unchanged {
                                return Ok(false);
                            }
                            let published = base_dir.join(CACHE_CURRENT);
                            if published.exists() {
                                fs::rename(&published, &previous).map_err(|error| {
                                    io_error(error, "stage previous Cargo cache publication")
                                })?;
                            }
                            if let Err(error) = fs::rename(&staging, &published) {
                                if previous.exists() {
                                    let _ = fs::rename(&previous, &published);
                                }
                                return Err(io_error(
                                    error,
                                    "publish complete Cargo cache projection",
                                ));
                            }
                            Ok(true)
                        },
                    )?;
                    if swapped {
                        // The superseded projection is unreachable; readers only
                        // need the lock for the swap, not this potentially huge delete.
                        if previous.exists() {
                            fs::remove_dir_all(&previous).map_err(|error| {
                                io_error(error, "remove superseded Cargo cache projection")
                            })?;
                        }
                        return Ok(());
                    }
                }
            })();
            if result.is_err() && staging.exists() {
                let _ = fs::remove_dir_all(&staging);
            }
            result
        },
    )
}

#[derive(Clone, Copy)]
enum CacheTransfer {
    Copy,
    Link,
    /// Link the finished run's artifacts over the snapshot. The run keeps its
    /// own files: callers such as runner refresh read their build output after
    /// publishing it.
    Replace,
}

fn copy_cargo_cache(from: &Path, to: &Path, transfer: CacheTransfer) -> Result<()> {
    for entry in
        fs::read_dir(from).map_err(|error| io_error(error, "read Cargo cache projection"))?
    {
        let entry = entry.map_err(|error| io_error(error, "read Cargo cache entry"))?;
        let name = entry.file_name();
        if is_lifecycle_sidecar(&name) || is_cargo_coordination_state(&name) {
            continue;
        }
        let source = entry.path();
        let metadata = fs::symlink_metadata(&source)
            .map_err(|error| io_error(error, "stat Cargo cache entry"))?;
        let dest = to.join(&name);
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            fs::create_dir_all(&dest)
                .map_err(|error| io_error(error, "create Cargo cache directory"))?;
            copy_cargo_cache(&source, &dest, transfer)?;
            continue;
        }
        if dest.exists() && !matches!(transfer, CacheTransfer::Replace) {
            continue;
        }
        if dest.exists() {
            fs::remove_file(&dest)
                .map_err(|error| io_error(error, "replace Cargo cache artifact"))?;
        }
        if matches!(transfer, CacheTransfer::Link) {
            fs::hard_link(&source, &dest)
                .map_err(|error| io_error(error, "link Cargo cache artifact"))?;
        } else if matches!(transfer, CacheTransfer::Copy) || fs::hard_link(&source, &dest).is_err()
        {
            fs::copy(&source, &dest)
                .map_err(|error| io_error(error, "copy Cargo cache artifact"))?;
            // Cargo compares dep-info and dependency artifact timestamps. A
            // byte-identical copy with a fresh mtime invalidates that graph.
            let modified = metadata
                .modified()
                .map_err(|error| io_error(error, "read Cargo artifact mtime"))?;
            fs::File::open(&dest)
                .and_then(|file| file.set_modified(modified))
                .map_err(|error| io_error(error, "preserve Cargo artifact mtime"))?;
        }
    }
    Ok(())
}

fn is_cargo_coordination_state(name: &std::ffi::OsStr) -> bool {
    // Keep fingerprints, but not live locks, probe results, or incremental state.
    // Each Lab gate builds in a fresh, uniquely named workspace, so incremental
    // sessions do not carry across; they were 89% (39.7 of 45 GB) of the store
    // copied before every gate.
    matches!(
        name.to_str(),
        Some(".cargo-lock" | ".rustc_info.json" | "incremental")
    )
}

fn with_base_store_publication_lock<T>(
    base_dir: &Path,
    owner: &str,
    exclusive: bool,
    deadline: Option<Instant>,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let deadline = deadline.unwrap_or_else(|| Instant::now() + CARGO_TARGET_LEASE_WAIT);
    // Retention may reclaim the base store while a long run holds only its
    // private target. Re-create it so publication lands in a fresh store.
    let lock_path = base_dir.join(LOCK_FILE);
    let lease_error =
        |operation, source| cargo_lease_io_error(base_dir, &lock_path, owner, operation, source);
    fs::create_dir_all(base_dir)
        .map_err(|source| lease_error("create Cargo cache base store", source))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|source| lease_error("open Cargo cache publication lock", source))?;
    let started = Instant::now();
    let mut contention_polls = 0_u64;
    loop {
        match if exclusive {
            lock.try_lock_exclusive()
        } else {
            FileExt::try_lock_shared(&lock)
        } {
            Ok(true) => break,
            Ok(false) => contention_polls = contention_polls.saturating_add(1),
            Err(source) => return Err(lease_error("lock Cargo cache publication", source)),
        }
        if Instant::now() >= deadline {
            return Err(cargo_target_publication_wait_error(
                base_dir,
                owner,
                started.elapsed(),
                "deadline_exhausted",
                contention_polls,
            ));
        }
        std::thread::sleep(CARGO_TARGET_LEASE_POLL);
    }
    if exclusive {
        write_lifecycle(base_dir, Some(owner), SystemTime::now())?;
    }
    let result = operation();
    FileExt::unlock(&lock).map_err(|error| io_error(error, "unlock Cargo cache publication"))?;
    if exclusive {
        let _ = fs::remove_file(base_dir.join(LEASE_FILE));
    }
    let _ = write_last_used(base_dir, SystemTime::now());
    result
}

fn cargo_target_publication_wait_error(
    target_dir: &Path,
    waiting_owner: &str,
    waited: Duration,
    reason: &str,
    contention_polls: u64,
) -> Error {
    let holder_owner = read_owner(target_dir).unwrap_or_else(|| "unknown".to_string());
    let holder_lease_age_ms = fs::metadata(target_dir.join(LEASE_FILE))
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default()
                .as_millis()
        });
    let mut error = Error::validation_invalid_argument(
        "shared_cargo_target",
        format!(
            "warm Cargo cache publication lock {reason} after {} ms; holder `{holder_owner}` has {} observed contention polls",
            waited.as_millis(),
            contention_polls,
        ),
        Some(target_dir.display().to_string()),
        Some(vec![
            "retry after the reported warm-cache holder finishes".to_string(),
            "homeboy cleanup --include shared-cargo-targets --apply".to_string(),
        ]),
    )
    .with_retryable(true)
    .with_hint("Retry after the reported warm-cache holder finishes.")
    .with_hint("If the holder is stale, inspect and clean cache stores with `homeboy cleanup --include shared-cargo-targets --apply`.");
    error.details["waiting_owner"] = json!(waiting_owner);
    error.details["holder_owner"] = json!(holder_owner);
    error.details["lock_path"] = json!(target_dir.join(LOCK_FILE));
    error.details["waited_ms"] = json!(waited.as_millis());
    error.details["reason"] = json!(reason);
    error.details["queue"] = json!({
        "contention_polls": contention_polls,
        "position": "unknown",
    });
    error.details["progress"] = json!({
        "holder_lease_present": holder_lease_age_ms.is_some(),
        "holder_lease_age_ms": holder_lease_age_ms,
    });
    error
}

fn resolve_explicit_cargo_target(source_path: &Path, target: &str) -> PathBuf {
    let target_dir = PathBuf::from(target);
    if target_dir.is_absolute() {
        target_dir
    } else {
        source_path.join(target_dir)
    }
}

fn acquire_explicit_cargo_target(
    owner: &str,
    source_path: &Path,
    target: &str,
) -> Result<ManagedCargoTarget> {
    let root = shared_cargo_target_root()?;
    fs::create_dir_all(&root)
        .map_err(|error| io_error(error, "create explicit Cargo target lifecycle root"))?;
    acquire_explicit_cargo_target_in(&root, owner, source_path, target, SystemTime::now())
}

fn acquire_explicit_cargo_target_in(
    root: &Path,
    owner: &str,
    source_path: &Path,
    target: &str,
    now: SystemTime,
) -> Result<ManagedCargoTarget> {
    let target_dir = resolve_explicit_cargo_target(source_path, target);
    let registry_owner = format!("explicit-cargo-target:{}", target_dir.to_string_lossy());
    let lease = acquire_shared_cargo_target_in(root, &registry_owner, now)?;
    let record = ExplicitCargoTargetRecord {
        path: target_dir.to_string_lossy().to_string(),
    };
    fs::write(
        lease.target_dir().join(EXPLICIT_TARGET_FILE),
        serde_json::to_vec(&record).expect("explicit Cargo target record serializes"),
    )
    .map_err(|error| io_error(error, "write explicit Cargo target lifecycle record"))?;
    Ok(ManagedCargoTarget {
        target_dir,
        resolution: "local",
        owner: owner.to_string(),
        promote_to: None,
        gate_source: None,
        _lease: Some(lease),
        _source_lock: None,
    })
}

/// Collect the target identity from repository inputs and the declared child
/// environment. Cargo fingerprints individual crates within the selected
/// target, while this boundary prevents incompatible build universes sharing it.
/// `Cargo.lock` is deliberately absent: every release rewrites it, and Cargo
/// already separates crate versions inside one target, so keying on it only
/// cold-started the next build after each release (Extra-Chill/homeboy#16899).
pub fn cargo_target_compatibility(
    source_path: &Path,
    declared_environment: &[(&str, &str)],
) -> CargoTargetCompatibility {
    let mut inputs = BTreeMap::new();
    inputs.insert(
        "repository".to_string(),
        cargo_target_repository_identity(source_path),
    );
    inputs.insert(
        "platform".to_string(),
        format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
    );
    for name in [
        "rust-toolchain",
        "rust-toolchain.toml",
        ".cargo/config",
        ".cargo/config.toml",
    ] {
        let path = source_path.join(name);
        let digest = fs::read(&path)
            .map(|bytes| content_hash::sha256_hex(&bytes))
            .unwrap_or_else(|_| "absent".to_string());
        inputs.insert(format!("input:{name}"), digest);
    }
    for (name, value) in declared_environment {
        if cargo_compatibility_environment_name(name) {
            inputs.insert(format!("env:{name}"), (*value).to_string());
        }
    }
    CargoTargetCompatibility {
        identity: content_hash::sha256_hex(
            &serde_json::to_vec(&inputs).expect("Cargo compatibility inputs serialize"),
        ),
    }
}

fn cargo_compatibility_environment_name(name: &str) -> bool {
    matches!(
        name,
        "CARGO_BUILD_TARGET"
            | "CARGO_BUILD_RUSTFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "CARGO_INCREMENTAL"
            | "CARGO_PROFILE"
            | "RUSTC"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "RUSTDOCFLAGS"
            | "RUSTFLAGS"
    ) || name.starts_with("CARGO_FEATURE_")
        || name == "HOMEBOY_CARGO_FEATURES"
}

/// Cargo itself separates compatible crate fingerprints inside one target
/// directory. The store key therefore identifies the repository rather than a
/// checkout path or current HEAD, allowing divergent worktrees to reuse it.
fn cargo_target_repository_identity(source_path: &Path) -> String {
    let remote = crate::git::resolve_default_remote(source_path);
    let remote_url = crate::git::run_git_output(
        source_path.as_ref(),
        &["config", "--get", &format!("remote.{remote}.url")],
        "git",
    )
    .ok()
    .filter(|output| output.status.success())
    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
    .filter(|value| !value.is_empty());
    if let Some(remote_url) = remote_url {
        return remote_url;
    }

    crate::git::git_common_dir(source_path.as_ref(), None)
        .ok()
        .unwrap_or_else(|| source_path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

/// Resolve the one shared Cargo store used by producers, cleanup, and reports.
/// The environment is useful for one process; the persisted setting is for the
/// host. Without either, the store lives under the Homeboy data root.
pub fn shared_cargo_target_root() -> Result<PathBuf> {
    let configured = crate::defaults::load_config().cargo_target_root;
    resolve_shared_cargo_target_root(
        std::env::var(HOMEBOY_CARGO_TARGET_ROOT_ENV).ok().as_deref(),
        configured.as_deref(),
    )
}

fn resolve_shared_cargo_target_root(
    env: Option<&str>,
    configured: Option<&str>,
) -> Result<PathBuf> {
    for path in [env, configured].into_iter().flatten() {
        if !path.trim().is_empty() {
            return Ok(homeboy_paths::expand_tilde_path(path));
        }
    }
    homeboy_paths::cargo_targets_store()
}

pub(crate) fn acquire_shared_cargo_target_in(
    root: &Path,
    owner: &str,
    now: SystemTime,
) -> Result<SharedCargoTargetLease> {
    acquire_shared_cargo_target_in_until(
        root,
        owner,
        now,
        Instant::now() + CARGO_TARGET_LEASE_WAIT,
        || false,
    )
}

fn acquire_shared_cargo_target_in_until(
    root: &Path,
    owner: &str,
    now: SystemTime,
    deadline: Instant,
    cancellation_requested: impl Fn() -> bool,
) -> Result<SharedCargoTargetLease> {
    let target_dir = shared_store_dir(root, owner);
    let lock_path = target_dir.join(LOCK_FILE);
    let error =
        |operation, source| cargo_lease_io_error(&target_dir, &lock_path, owner, operation, source);
    fs::create_dir_all(&target_dir).map_err(|source| error("create target directory", source))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|source| error("open lease lock", source))?;
    let started = Instant::now();
    loop {
        if cancellation_requested() {
            return Err(cargo_target_lease_wait_error(
                &target_dir,
                owner,
                started.elapsed(),
                "cancelled",
            ));
        }
        match FileExt::try_lock_shared(&lock) {
            Ok(true) => break,
            Ok(false) => {}
            Err(source) => return Err(error("acquire lease lock", source)),
        }
        if Instant::now() >= deadline {
            return Err(cargo_target_lease_wait_error(
                &target_dir,
                owner,
                started.elapsed(),
                "deadline_exhausted",
            ));
        }
        std::thread::sleep(
            CARGO_TARGET_LEASE_POLL.min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    write_lifecycle(&target_dir, Some(owner), now)
        .map_err(|error| with_cargo_lease_io_context(error, &target_dir, &lock_path, owner))?;
    Ok(SharedCargoTargetLease { target_dir, lock })
}

fn cargo_target_lease_wait_error(
    target_dir: &Path,
    owner: &str,
    waited: Duration,
    reason: &str,
) -> Error {
    let mut error = Error::validation_invalid_argument(
        "shared_cargo_target",
        format!(
            "shared Cargo target lease {reason} after {} ms; active cleanup or another Homeboy process may hold {}",
            waited.as_millis(),
            target_dir.join(LOCK_FILE).display()
        ),
        Some(target_dir.display().to_string()),
        Some(vec![
            "retry after the active Homeboy operation finishes".to_string(),
            "homeboy cleanup --include shared-cargo-targets --apply".to_string(),
        ]),
    )
    .with_retryable(true)
    .with_hint("Retry after the active Homeboy operation finishes.")
    .with_hint("If no operation is active, inspect and clean stale cache stores with `homeboy cleanup --include shared-cargo-targets --apply`.");
    error.details["owner"] = json!(owner);
    error.details["lease_identity"] = json!(owner);
    error.details["target_path"] = json!(target_dir);
    if reason == "deadline_exhausted" {
        let os_error = fs4::lock_contended_error().to_string();
        error
            .message
            .push_str(&format!("; lease `{owner}`: {os_error}"));
        error.details["os_error"] = json!(os_error);
    }
    error.details["lock_path"] = json!(target_dir.join(LOCK_FILE));
    error.details["waited_ms"] = json!(waited.as_millis());
    error.details["reason"] = json!(reason);
    error
}

pub fn cleanup_shared_cargo_targets(
    options: CargoTargetCleanupOptions,
) -> Result<CargoTargetCleanupOutput> {
    cleanup_shared_cargo_targets_with_reserve_deficit(options, None)
}

fn cleanup_shared_cargo_targets_with_reserve_deficit(
    options: CargoTargetCleanupOptions,
    reserve_deficit_bytes: Option<u64>,
) -> Result<CargoTargetCleanupOutput> {
    let root = options.root.unwrap_or(shared_cargo_target_root()?);
    let mut reserve_deficit_bytes = match reserve_deficit_bytes {
        Some(deficit) => deficit,
        None => {
            let reserve = crate::capacity::CapacityReserve::configured_for_path(&root);
            reserve
                .bytes
                .saturating_sub(filesystem_capacity(&root)?.available_bytes)
        }
    };
    let mut stores = inventory(&root, options.now, options.older_than, options.lease_ttl)?;
    let inventory_bytes: u64 = stores.iter().map(|store| store.size_bytes).sum();
    stores.sort_by(order_stores);
    let start = options
        .cursor
        .as_ref()
        .and_then(|cursor| {
            stores
                .iter()
                .position(|store| &store.path == cursor)
                .map(|index| index + 1)
        })
        .unwrap_or(0);
    let mut retained_by_reason = BTreeMap::new();
    let mut candidates = Vec::new();
    // Caller-owned paths and stores subject to the mtime idle floor do not
    // participate in the lifecycle-backed size budget.
    let mut remaining: u64 = stores
        .iter()
        .filter(|store| !store.uses_mtime_fallback())
        .filter(|store| {
            !store
                .reasons
                .iter()
                .any(|reason| reason.starts_with("skipped:"))
        })
        .map(|store| store.size_bytes)
        .sum();
    let mut has_more = false;
    let mut time_budget_exhausted = false;
    let mut inspected_count = 0;
    let mut last_inspected = None;

    for store in stores.iter().skip(start) {
        if options
            .deadline
            .is_some_and(|deadline| SystemTime::now() >= deadline)
        {
            has_more = true;
            time_budget_exhausted = true;
            break;
        }
        if inspected_count == options.limit {
            has_more = true;
            break;
        }
        inspected_count += 1;
        last_inspected = Some(store.path.clone());
        if let Some(reason) = store
            .reasons
            .iter()
            .find(|reason| reason.starts_with("skipped:"))
        {
            *retained_by_reason
                .entry(reason.trim_start_matches("skipped:").to_string())
                .or_default() += 1;
            continue;
        }
        if store.reasons.iter().any(|reason| reason == "active_lease") {
            *retained_by_reason
                .entry("active lease".to_string())
                .or_default() += 1;
            continue;
        }
        let mtime_fallback = store.uses_mtime_fallback();
        let capacity_eligible = reserve_deficit_bytes > 0;
        // Without a lifecycle timestamp, age is a hard safety floor, even
        // under size or reserve pressure. An orphaned explicit registration
        // is always eligible because it holds no caller-owned bytes.
        let eligible = store.age_expired()
            || store
                .reasons
                .iter()
                .any(|reason| reason == "orphaned_explicit_registration")
            || (!mtime_fallback && (remaining > options.max_bytes || capacity_eligible));
        if !eligible {
            *retained_by_reason
                .entry("within age and size budget".to_string())
                .or_default() += 1;
            continue;
        }
        if !mtime_fallback {
            remaining = remaining.saturating_sub(store.size_bytes);
        }
        reserve_deficit_bytes = reserve_deficit_bytes.saturating_sub(store.size_bytes);
        let mut candidate = store.clone();
        if capacity_eligible {
            candidate.reasons.push("capacity_reserve".to_string());
        }
        candidates.push(candidate);
    }

    let mut applied_count = 0;
    let mut reclaimed_bytes = 0;
    if options.apply {
        for store in &candidates {
            let path = Path::new(&store.path);
            let idle_floor = store.uses_mtime_fallback().then_some(options.older_than);
            match remove_store_if_unleased(path, options.now, options.lease_ttl, idle_floor)? {
                RemoveOutcome::Removed => {
                    applied_count += 1;
                    reclaimed_bytes += store.size_bytes;
                }
                RemoveOutcome::Protected => {
                    *retained_by_reason
                        .entry("lease acquired during cleanup".to_string())
                        .or_default() += 1
                }
                RemoveOutcome::NoLongerIdle => {
                    *retained_by_reason
                        .entry("store changed during cleanup".to_string())
                        .or_default() += 1
                }
                RemoveOutcome::Missing => {}
            }
        }
    }
    let next_cursor = last_inspected.filter(|_| has_more);
    let next_command = next_cursor.as_ref().map(|cursor| {
        let apply = if options.apply { " --apply" } else { "" };
        format!(
            "homeboy cleanup --include shared-cargo-targets{apply} --cursor {}",
            quote_path(cursor)
        )
    });
    let skipped_count = retained_by_reason.values().sum();
    Ok(CargoTargetCleanupOutput {
        command: "cleanup.shared_cargo_targets",
        mode: if options.apply { "apply" } else { "dry_run" },
        root: root.to_string_lossy().to_string(),
        storage: storage_status(&root, options.now, options.older_than, options.lease_ttl)?,
        inventory_bytes,
        inventory_count: stores.len(),
        inspected_count,
        candidate_count: candidates.len(),
        applied_count,
        skipped_count,
        reclaimed_bytes,
        continuation_required: has_more,
        time_budget_exhausted,
        next_cursor,
        next_command,
        retained_by_reason,
        candidates,
    })
}

/// Read the complete shared-store lifecycle inventory for a bounded reporting
/// projection. This never acquires a deletion lock or mutates a store.
pub fn shared_cargo_target_inventory(
    root: Option<PathBuf>,
    now: SystemTime,
    older_than: Duration,
    lease_ttl: Duration,
) -> Result<Vec<CargoTargetStore>> {
    let root = root.unwrap_or(shared_cargo_target_root()?);
    let mut stores = inventory(&root, now, older_than, lease_ttl)?;
    stores.sort_by(order_stores);
    Ok(stores)
}

/// Capacity and lifecycle facts for retained-storage reporting.
fn storage_status(
    root: &Path,
    now: SystemTime,
    older_than: Duration,
    lease_ttl: Duration,
) -> Result<CargoTargetStorageStatus> {
    let retention = crate::defaults::load_config().retention;
    let capacity = filesystem_capacity(root)?;
    let stores = inventory(root, now, older_than, lease_ttl)?;
    let managed_bytes = stores
        .iter()
        .filter(|store| !is_caller_owned_explicit_target(store))
        .map(|store| store.size_bytes)
        .sum();
    let protected_bytes = stores
        .iter()
        .filter(|store| !is_caller_owned_explicit_target(store))
        .filter(|store| store.reasons.iter().any(|reason| reason == "active_lease"))
        .map(|store| store.size_bytes)
        .sum();
    Ok(CargoTargetStorageStatus {
        root: root.display().to_string(),
        filesystem: capacity.filesystem,
        available_bytes: capacity.available_bytes,
        available_inodes: capacity.available_inodes,
        reserve_bytes: retention.shared_store_reserve_bytes,
        reserve_inodes: retention.shared_store_reserve_inodes,
        managed_bytes,
        protected_bytes,
        cleanup_command: "homeboy cleanup --include shared-cargo-targets --apply".to_string(),
    })
}

fn admit_shared_cargo_target(root: &Path) -> Result<()> {
    fs::create_dir_all(root).map_err(|error| io_error(error, "create shared Cargo target root"))?;
    let retention = crate::defaults::load_config().retention;
    let capacity = filesystem_capacity(root)?;
    let reserve = crate::capacity::CapacityReserve::configured_for_path(root);
    let admission_retention = crate::defaults::RetentionConfig {
        shared_store_reserve_bytes: reserve.bytes,
        shared_store_reserve_inodes: reserve.inodes,
        ..retention.clone()
    };
    admit_shared_cargo_target_after_bounded_retention(root, &admission_retention, capacity, || {
        // The automatic owner is bounded and single-flight across processes.
        // A busy pass is followed by this fresh measurement, never assumed to
        // have restored capacity.
        super::run_automatic_cargo_retention(super::automatic_retention_deadline(&retention))?;
        filesystem_capacity(root)
    })
}

/// Run one bounded retention pass only when a new build would breach the
/// configured reserve, then require a fresh capacity measurement before
/// admitting it.
fn admit_shared_cargo_target_after_bounded_retention<Retain>(
    root: &Path,
    retention: &crate::defaults::RetentionConfig,
    capacity: FilesystemCapacity,
    mut retain: Retain,
) -> Result<()>
where
    Retain: FnMut() -> Result<FilesystemCapacity>,
{
    if capacity.available_bytes >= retention.shared_store_reserve_bytes
        && capacity.available_inodes >= retention.shared_store_reserve_inodes
    {
        return Ok(());
    }
    admit_shared_cargo_target_with_capacity(root, retention, retain()?)
}

fn admit_shared_cargo_target_with_capacity(
    root: &Path,
    retention: &crate::defaults::RetentionConfig,
    capacity: FilesystemCapacity,
) -> Result<()> {
    if capacity.available_bytes >= retention.shared_store_reserve_bytes
        && capacity.available_inodes >= retention.shared_store_reserve_inodes
    {
        return Ok(());
    }
    let stores = inventory(
        root,
        SystemTime::now(),
        Duration::from_secs(retention.shared_store_days.saturating_mul(86_400)),
        Duration::from_secs(retention.shared_store_lease_seconds),
    )?;
    let mut reclaimable: Vec<_> = stores
        .iter()
        .filter(|store| {
            !store
                .reasons
                .iter()
                .any(|reason| reason.starts_with("skipped:") || reason == "active_lease")
        })
        .filter(|store| !store.uses_mtime_fallback() || store.age_expired())
        .collect();
    reclaimable.sort_by_key(|store| std::cmp::Reverse(store.size_bytes));
    let reclaimable_bytes: u64 = reclaimable.iter().map(|store| store.size_bytes).sum();
    let caller_owned_bytes: u64 = stores
        .iter()
        .filter(|store| is_caller_owned_explicit_target(store))
        .map(|store| store.size_bytes)
        .sum();
    let active_lease_bytes: u64 = stores
        .iter()
        .filter(|store| !is_caller_owned_explicit_target(store))
        .filter(|store| store.reasons.iter().any(|reason| reason == "active_lease"))
        .map(|store| store.size_bytes)
        .sum();
    let protected_bytes: u64 = stores
        .iter()
        .filter(|store| !is_caller_owned_explicit_target(store))
        .filter(|store| store.reasons.iter().any(|reason| reason == "active_lease"))
        .map(|store| store.size_bytes)
        .sum();
    let inventory_command = "homeboy cleanup --include shared-cargo-targets --limit 5";
    let apply_command = "homeboy cleanup --include shared-cargo-targets --apply";
    let no_eligible_reclaim = reclaimable_bytes == 0;
    let message = if no_eligible_reclaim {
        if caller_owned_bytes > 0 {
            "target filesystem is below the configured free-space reserve; no eligible Homeboy-managed Cargo store can be reclaimed (caller-owned explicit targets are retained)"
        } else {
            "target filesystem is below the configured free-space reserve; no eligible Homeboy-managed Cargo store can be reclaimed"
        }
    } else {
        "target filesystem does not satisfy the configured free-space reserve"
    };
    let recovery_command = if no_eligible_reclaim {
        inventory_command
    } else {
        apply_command
    };
    let mut error = Error::validation_invalid_argument(
        "shared_cargo_target",
        message,
        Some(root.display().to_string()),
        Some(vec![recovery_command.to_string()]),
    );
    error.details["filesystem"] = json!(capacity.filesystem);
    error.details["available_bytes"] = json!(capacity.available_bytes);
    error.details["available_inodes"] = json!(capacity.available_inodes);
    error.details["reserve_bytes"] = json!(retention.shared_store_reserve_bytes);
    error.details["reserve_inodes"] = json!(retention.shared_store_reserve_inodes);
    error.details["eligible_reclaimable_bytes"] = json!(reclaimable_bytes);
    error.details["caller_owned_bytes"] = json!(caller_owned_bytes);
    error.details["active_lease_bytes"] = json!(active_lease_bytes);
    error.details["protected_bytes"] = json!(protected_bytes);
    error.details["largest_reclaimable_stores"] = json!(reclaimable
        .into_iter()
        .take(5)
        .map(|store| json!({ "path": store.path, "size_bytes": store.size_bytes }))
        .collect::<Vec<_>>());
    error.details["cleanup_command"] = json!(recovery_command);
    error.details["inventory_command"] = json!(inventory_command);
    error.details["recovery"] = json!(if no_eligible_reclaim {
        "Inspect the bounded inventory, stop any owning build, and reclaim caller-owned targets only through their owner."
    } else {
        "Apply the eligible Homeboy-managed stores, then retry admission."
    });
    if no_eligible_reclaim {
        error = error.with_hint(format!(
            "No safe Homeboy reclaim is available. Inspect the bounded inventory with `{inventory_command}`; caller-owned targets require recovery by their owning build or operator."
        ));
    } else {
        error = error.with_hint(format!(
            "Reclaim eligible shared Cargo stores with `{apply_command}`, then retry."
        ));
    }
    Err(error)
}

struct FilesystemCapacity {
    filesystem: String,
    available_bytes: u64,
    available_inodes: u64,
}

#[cfg(unix)]
fn filesystem_capacity(path: &Path) -> Result<FilesystemCapacity> {
    use std::os::unix::fs::MetadataExt;

    let probe = existing_ancestor(path);
    let budget = crate::observation::disk_budget::disk_budget(
        probe,
        "shared Cargo target",
        "filesystem capacity is unavailable",
    );
    let available_bytes = budget.available_bytes.ok_or_else(|| {
        Error::internal_unexpected("shared Cargo target filesystem capacity is unavailable")
    })?;
    let metadata = fs::metadata(probe)
        .map_err(|error| io_error(error, "stat shared Cargo target filesystem"))?;
    Ok(FilesystemCapacity {
        filesystem: format!("device:{}", metadata.dev()),
        available_bytes,
        available_inodes: budget.available_inodes.unwrap_or(u64::MAX),
    })
}

fn existing_ancestor(path: &Path) -> &Path {
    path.ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or(path)
}

#[cfg(not(unix))]
fn filesystem_capacity(path: &Path) -> Result<FilesystemCapacity> {
    Ok(FilesystemCapacity {
        filesystem: path.display().to_string(),
        available_bytes: u64::MAX,
        available_inodes: u64::MAX,
    })
}

#[derive(PartialEq, Eq)]
enum RemoveOutcome {
    Removed,
    Protected,
    NoLongerIdle,
    Missing,
}

fn remove_store_if_unleased(
    path: &Path,
    now: SystemTime,
    lease_ttl: Duration,
    idle_floor: Option<Duration>,
) -> Result<RemoveOutcome> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => metadata,
        Ok(_) => return Ok(RemoveOutcome::Protected),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RemoveOutcome::Missing);
        }
        Err(error) => return Err(io_error(error, "stat shared Cargo target for cleanup")),
    };
    let lock_path = path.join(LOCK_FILE);
    let mut open = OpenOptions::new();
    open.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut root_mtime = None;
    let lock = match open.open(&lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(idle_floor) = idle_floor else {
                return Ok(RemoveOutcome::Missing);
            };
            let Ok(modified) = metadata.modified() else {
                return Ok(RemoveOutcome::NoLongerIdle);
            };
            if now.duration_since(modified).unwrap_or_default() < idle_floor {
                return Ok(RemoveOutcome::NoLongerIdle);
            }
            // Creating the lock updates the root mtime. Remember the old
            // value so our own write does not make an idle store look busy.
            match open.create_new(true).open(&lock_path) {
                Ok(lock) => {
                    root_mtime = Some(modified);
                    lock
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(RemoveOutcome::Protected);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(RemoveOutcome::Missing);
                }
                Err(error) => {
                    return Err(io_error(
                        error,
                        "create shared Cargo target lock for cleanup",
                    ));
                }
            }
        }
        Err(error) => return Err(io_error(error, "open shared Cargo target lock for cleanup")),
    };
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Ok(RemoveOutcome::Protected);
    }
    match lock.try_lock_exclusive() {
        Ok(true) => {}
        Ok(false) | Err(_) => return Ok(RemoveOutcome::Protected),
    }
    if gate_pool::has_candidate(path) || lease_is_fresh(path, now, lease_ttl)? {
        return Ok(RemoveOutcome::Protected);
    }
    if let Some(idle_floor) = idle_floor {
        if !sidecar_absent(path, LAST_USED_FILE)
            || !sidecar_absent(path, EXPLICIT_TARGET_FILE)
            || path.parent().is_some_and(|root| {
                overlaps_registered_target(path, &canonical_explicit_targets(root))
            })
        {
            return Ok(RemoveOutcome::NoLongerIdle);
        }
        let usage = store_usage(path, root_mtime.is_none())?;
        if usage
            .newest_modified
            .max(root_mtime)
            .is_none_or(|mtime| now.duration_since(mtime).unwrap_or_default() < idle_floor)
        {
            return Ok(RemoveOutcome::NoLongerIdle);
        }
        if super::cargo_target_lock_is_held(path) {
            return Ok(RemoveOutcome::Protected);
        }
    }
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(RemoveOutcome::Removed),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RemoveOutcome::Missing),
        Err(error) => Err(io_error(error, "remove shared Cargo target")),
    }
}

/// Best-effort bounded retention after a shared store is acquired. An
/// eviction failure never fails the acquisition.
fn retain_recent_shared_cargo_targets(root: &Path, current: &[&Path]) {
    let retention = crate::defaults::load_config().retention;
    // Budget for one repository's gate slots and warm base cache.
    let keep = gate_pool::POOL_SLOTS + 1;
    if let Err(error) = evict_stale_shared_cargo_targets(
        root,
        current,
        keep,
        SystemTime::now(),
        Duration::from_secs(retention.shared_store_lease_seconds),
    ) {
        crate::log_status!(
            "cargo",
            "Shared Cargo target eviction skipped: {}",
            error.message
        );
    }
}

/// Remove idle single-use stores and all but the `keep` most recently used
/// idle reusable stores under `root`, never one in `current`.
/// Recency is the `.homeboy-last-used-ms` sidecar
/// written on every acquire and final release; the directory mtime is
/// unusable because opening `.homeboy-lock` creates or touches an entry in it.
///
/// In-use safety is the same predicate `homeboy cleanup --include
/// shared-cargo-targets` applies: a store whose lock is held or whose lease
/// sidecar is fresh is active, and removal itself goes through
/// [`remove_store_if_unleased`], which re-checks both under the exclusive
/// lock. A base store is also in use while any run-private store derived from
/// it (owner `<base owner>:run:...`) is active, because that run promotes into
/// it on release. Caller-owned explicit registrations are retained unless they
/// hold strayed Cargo output, which is Homeboy-owned. The count-based eviction
/// only handles lifecycle-backed stores; shared-store cleanup applies the age
/// floor to stores without lifecycle timestamps.
/// Returns the removed store paths.
fn evict_stale_shared_cargo_targets(
    root: &Path,
    current: &[&Path],
    keep: usize,
    now: SystemTime,
    lease_ttl: Duration,
) -> Result<Vec<PathBuf>> {
    let entries =
        fs::read_dir(root).map_err(|error| io_error(error, "list shared Cargo target root"))?;
    let mut active_run_bases = Vec::new();
    let mut idle = Vec::new();
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        // A caller-owned explicit registration is retained unless it holds
        // Cargo output (Extra-Chill/homeboy#16187): those bytes are
        // Homeboy-owned and evictable when the store is idle. A lifecycle-only
        // registration, or one whose contents cannot be measured, is kept.
        let explicit = !sidecar_absent(&path, EXPLICIT_TARGET_FILE);
        if explicit && !matches!(path_size(&path), Ok(bytes) if bytes > 0) {
            continue;
        }
        let Some(last_used_unix_ms) = last_used(&path) else {
            continue;
        };
        let owner = read_owner(&path);
        let run_base = owner
            .as_deref()
            .filter(|_| !explicit)
            .and_then(run_base_owner);
        // An unreadable lock is treated as held: never evict on doubt.
        if store_is_active(&path, now, lease_ttl).unwrap_or(true) {
            active_run_bases.extend(run_base.map(str::to_owned));
            continue;
        }
        if current.iter().any(|used| *used == path.as_path()) {
            continue;
        }
        let single_use = run_base.is_some();
        idle.push((last_used_unix_ms, path, owner, single_use));
    }
    idle.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut reusable_budget = keep;
    let mut removed = Vec::new();
    for (_, path, owner, single_use) in idle {
        if !single_use && reusable_budget > 0 {
            reusable_budget -= 1;
            continue;
        }
        if owner.is_some_and(|owner| active_run_bases.contains(&owner)) {
            continue;
        }
        if matches!(
            remove_store_if_unleased(&path, now, lease_ttl, None),
            Ok(RemoveOutcome::Removed)
        ) {
            removed.push(path);
        }
    }
    Ok(removed)
}

/// Isolated gates and run-private managed builds share the recorded owner
/// suffix `:run:<pid>:<started>:<sequence>`.
fn run_base_owner(owner: &str) -> Option<&str> {
    let (base, suffix) = owner.rsplit_once(":run:")?;
    let (pid, rest) = suffix.split_once(':')?;
    let (started, sequence) = rest.split_once(':')?;
    pid.parse::<u32>().ok()?;
    started.parse::<u128>().ok()?;
    sequence.parse::<u64>().ok()?;
    Some(base)
}

fn inventory(
    root: &Path,
    now: SystemTime,
    older_than: Duration,
    lease_ttl: Duration,
) -> Result<Vec<CargoTargetStore>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut stores = Vec::new();
    let mut registered_targets = None;
    for entry in
        fs::read_dir(root).map_err(|error| io_error(error, "read shared Cargo target root"))?
    {
        let entry = entry.map_err(|error| io_error(error, "read shared Cargo target entry"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| io_error(error, "stat shared Cargo target entry"))?;
        if metadata.file_type().is_symlink() {
            stores.push(skipped_store(&path, "direct-child symlink"));
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        match explicit_target_record(&path) {
            Ok(Some(record)) => {
                // A registration directory is a lifecycle-only container for a
                // caller-owned target (Extra-Chill/homeboy#16187). Cargo output
                // observed inside it is Homeboy's responsibility: those bytes
                // are inventoried and reclaimed like any managed store, and a
                // registration whose recorded target vanished is an orphan.
                // The recorded external path itself is never touched.
                let active = store_is_active(&path, now, lease_ttl)?;
                let registration_bytes = path_size(&path)?;
                let target_path = PathBuf::from(&record.path);
                let last_used_unix_ms = last_used(&path).unwrap_or_default();
                if registration_bytes > 0 {
                    let mut reasons = Vec::new();
                    if is_expired(last_used_unix_ms, now, older_than) {
                        reasons.push("age_expired".to_string());
                    }
                    if active {
                        reasons.push("active_lease".to_string());
                    }
                    stores.push(CargoTargetStore {
                        path: path.to_string_lossy().to_string(),
                        owner: read_owner(&path),
                        size_bytes: registration_bytes,
                        last_used_unix_ms,
                        reasons,
                    });
                } else if !active && fs::symlink_metadata(&target_path).is_err() {
                    stores.push(CargoTargetStore {
                        path: path.to_string_lossy().to_string(),
                        owner: read_owner(&path),
                        size_bytes: 0,
                        last_used_unix_ms,
                        reasons: vec!["orphaned_explicit_registration".to_string()],
                    });
                } else {
                    let mut reasons = vec![format!("skipped:{CALLER_OWNED_EXPLICIT_TARGET}")];
                    if active {
                        reasons.push("active_lease".to_string());
                    }
                    stores.push(CargoTargetStore {
                        path: record.path,
                        owner: read_owner(&path),
                        size_bytes: observed_path_size(&target_path)?,
                        last_used_unix_ms,
                        reasons,
                    });
                }
                continue;
            }
            Ok(None) => {}
            Err(()) => {
                stores.push(skipped_store(
                    &path,
                    "invalid explicit Cargo target lifecycle record",
                ));
                continue;
            }
        }
        let last_used = last_used(&path);
        let mtime_fallback = last_used.is_none();
        if mtime_fallback {
            if !sidecar_absent(&path, LAST_USED_FILE) {
                stores.push(skipped_store(
                    &path,
                    "invalid shared Cargo target last-used record",
                ));
                continue;
            }
            let registered =
                registered_targets.get_or_insert_with(|| canonical_explicit_targets(root));
            if overlaps_registered_target(&path, registered) {
                stores.push(skipped_store(&path, CALLER_OWNED_EXPLICIT_TARGET));
                continue;
            }
        }
        let usage = store_usage(&path, true)?;
        let last_used_unix_ms = last_used
            .or_else(|| {
                usage.newest_modified.map(|modified| {
                    modified
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64
                })
            })
            .unwrap_or_default();
        let mut reasons = Vec::new();
        if mtime_fallback {
            reasons.push(MTIME_FALLBACK.to_string());
        }
        if (!mtime_fallback || usage.newest_modified.is_some())
            && is_expired(last_used_unix_ms, now, older_than)
        {
            reasons.push("age_expired".to_string());
        }
        if store_is_active(&path, now, lease_ttl)?
            || (mtime_fallback && super::cargo_target_lock_is_held(&path))
        {
            reasons.push("active_lease".to_string());
        }
        stores.push(CargoTargetStore {
            path: path.to_string_lossy().to_string(),
            owner: read_owner(&path),
            size_bytes: usage.logical_bytes,
            last_used_unix_ms,
            reasons,
        });
    }
    Ok(stores)
}

/// Whether `path` is (or directly holds) a Homeboy-managed Cargo store, proven
/// by its lifecycle sidecars. Such stores belong to `shared-cargo-targets`.
pub(super) fn is_homeboy_cargo_store(path: &Path) -> bool {
    [path, path.parent().unwrap_or(path)].iter().any(|dir| {
        [
            LOCK_FILE,
            LEASE_FILE,
            OWNER_FILE,
            LAST_USED_FILE,
            EXPLICIT_TARGET_FILE,
        ]
        .iter()
        .any(|sidecar| fs::symlink_metadata(dir.join(sidecar)).is_ok())
    })
}

/// Caller-owned targets a managed run registered under `root`. The shared
/// store's contract is that Homeboy never deletes these paths.
pub(super) fn registered_explicit_cargo_targets(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| explicit_target_record(&entry.path()).ok().flatten())
        .map(|record| PathBuf::from(record.path))
        .collect()
}

fn canonical_explicit_targets(root: &Path) -> Vec<PathBuf> {
    registered_explicit_cargo_targets(root)
        .iter()
        .filter_map(|target| target.canonicalize().ok())
        .collect()
}

fn overlaps_registered_target(path: &Path, registered: &[PathBuf]) -> bool {
    !registered.is_empty()
        && path.canonicalize().map_or(true, |path| {
            registered
                .iter()
                .any(|target| target.starts_with(&path) || path.starts_with(target))
        })
}

fn explicit_target_record(
    path: &Path,
) -> std::result::Result<Option<ExplicitCargoTargetRecord>, ()> {
    let record = path.join(EXPLICIT_TARGET_FILE);
    match fs::read(record) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn observed_path_size(path: &Path) -> Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => path_size(path),
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(io_error(error, "stat explicit Cargo target")),
    }
}

fn store_is_active(path: &Path, now: SystemTime, lease_ttl: Duration) -> Result<bool> {
    if gate_pool::has_candidate(path) {
        return Ok(true);
    }
    let lock_path = path.join(LOCK_FILE);
    let metadata = match fs::symlink_metadata(&lock_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return lease_is_fresh(path, now, lease_ttl);
        }
        Err(error) => {
            return Err(io_error(
                error,
                "stat shared Cargo target lock for inventory",
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(true);
    }
    let lock = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => {
            return Err(io_error(
                error,
                "open shared Cargo target lock for inventory",
            ));
        }
    };
    match lock.try_lock_exclusive() {
        Ok(true) => {
            FileExt::unlock(&lock)
                .map_err(|error| io_error(error, "unlock shared Cargo target inventory lock"))?;
            lease_is_fresh(path, now, lease_ttl)
        }
        Ok(false) | Err(_) => Ok(true),
    }
}

fn lease_is_fresh(path: &Path, now: SystemTime, ttl: Duration) -> Result<bool> {
    let modified =
        match fs::metadata(path.join(LEASE_FILE)).and_then(|metadata| metadata.modified()) {
            Ok(modified) => modified,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error(error, "stat shared Cargo target lease")),
        };
    Ok(now.duration_since(modified).unwrap_or_default() < ttl)
}

fn write_lifecycle(path: &Path, owner: Option<&str>, now: SystemTime) -> Result<()> {
    if let Some(owner) = owner {
        fs::write(path.join(OWNER_FILE), owner)
            .map_err(|error| io_error(error, "write shared Cargo target owner"))?;
    }
    fs::write(
        path.join(LEASE_FILE),
        now.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string(),
    )
    .map_err(|error| io_error(error, "write shared Cargo target lease"))?;
    write_last_used(path, now)
}

fn write_last_used(path: &Path, now: SystemTime) -> Result<()> {
    fs::write(
        path.join(LAST_USED_FILE),
        now.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string(),
    )
    .map_err(|error| io_error(error, "write shared Cargo target last-used"))
}

fn last_used(path: &Path) -> Option<u64> {
    fs::read_to_string(path.join(LAST_USED_FILE))
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

fn sidecar_absent(path: &Path, name: &str) -> bool {
    matches!(fs::symlink_metadata(path.join(name)), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn is_expired(last_used_unix_ms: u64, now: SystemTime, older_than: Duration) -> bool {
    now.duration_since(UNIX_EPOCH + Duration::from_millis(last_used_unix_ms))
        .unwrap_or_default()
        >= older_than
}

fn read_owner(path: &Path) -> Option<String> {
    fs::read_to_string(path.join(OWNER_FILE))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}
fn skipped_store(path: &Path, reason: &str) -> CargoTargetStore {
    CargoTargetStore {
        path: path.to_string_lossy().to_string(),
        owner: None,
        size_bytes: 0,
        last_used_unix_ms: 0,
        reasons: vec![format!("skipped:{reason}")],
    }
}

fn is_caller_owned_explicit_target(store: &CargoTargetStore) -> bool {
    store
        .reasons
        .iter()
        .any(|reason| reason == &format!("skipped:{CALLER_OWNED_EXPLICIT_TARGET}"))
}

fn order_stores(left: &CargoTargetStore, right: &CargoTargetStore) -> std::cmp::Ordering {
    left.last_used_unix_ms
        .cmp(&right.last_used_unix_ms)
        .then_with(|| right.size_bytes.cmp(&left.size_bytes))
        .then_with(|| left.path.cmp(&right.path))
}
fn path_size(path: &Path) -> Result<u64> {
    store_usage(path, true).map(|usage| usage.logical_bytes)
}

fn store_usage(path: &Path, include_root_mtime: bool) -> Result<super::path_usage::PathUsage> {
    use super::path_usage::{measure_path, PathUsageOptions};

    let include =
        |entry: &Path| entry == path || !entry.file_name().is_some_and(is_lifecycle_sidecar);
    measure_path(
        path,
        PathUsageOptions {
            entry_filter: Some(&include),
            ignore_root_mtime: !include_root_mtime,
            ..Default::default()
        },
    )
    .map(|result| result.usage)
}
fn cargo_lease_io_error(
    target: &Path,
    lock_path: &Path,
    identity: &str,
    operation: &str,
    source: std::io::Error,
) -> Error {
    let contention = source.kind() == std::io::ErrorKind::WouldBlock;
    let mut error = io_error(source, operation).with_retryable(contention);
    if contention {
        error.details["reason"] = json!("contention");
    }
    with_cargo_lease_io_context(error, target, lock_path, identity)
}

fn with_cargo_lease_io_context(
    mut error: Error,
    target: &Path,
    lock_path: &Path,
    identity: &str,
) -> Error {
    if !error.details["lease_identity"].is_null() {
        return error;
    }
    let Some(os_error) = error.details["error"].as_str() else {
        return error;
    };
    let operation = error.details["context"]
        .as_str()
        .unwrap_or("access Cargo cache");
    error.message = format!(
        "shared Cargo target lease `{identity}` at {}: {operation} ({}): {os_error}",
        target.display(),
        lock_path.display()
    );
    error.details["os_error"] = json!(os_error);
    error.details["target_path"] = json!(target);
    error.details["lock_path"] = json!(lock_path);
    error.details["lease_identity"] = json!(identity);
    error
}

fn io_error(error: std::io::Error, operation: &str) -> Error {
    Error::internal_io(error.to_string(), Some(operation.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    fn cleanup_shared_cargo_targets(
        options: CargoTargetCleanupOptions,
    ) -> Result<CargoTargetCleanupOutput> {
        super::cleanup_shared_cargo_targets_with_reserve_deficit(options, Some(0))
    }
    fn options(root: &Path, apply: bool, now: SystemTime) -> CargoTargetCleanupOptions {
        CargoTargetCleanupOptions {
            root: Some(root.to_path_buf()),
            apply,
            older_than: Duration::from_secs(60),
            lease_ttl: Duration::from_secs(3600),
            max_bytes: 10,
            limit: 10,
            cursor: None,
            now,
            deadline: None,
        }
    }
    fn store(root: &Path, owner: &str, bytes: usize, age: Duration, now: SystemTime) -> PathBuf {
        let lease = acquire_shared_cargo_target_in(root, owner, now).unwrap();
        let path = lease.target_dir().to_path_buf();
        fs::write(path.join("artifact"), vec![b'x'; bytes]).unwrap();
        drop(lease);
        write_last_used(&path, now.checked_sub(age).unwrap()).unwrap();
        path
    }
    fn unmanaged_store(root: &Path, now: SystemTime, name: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        let artifact = path.join("artifact");
        fs::write(&artifact, b"payload").unwrap();
        let stale = now.checked_sub(Duration::from_secs(61)).unwrap();
        set_modified(&artifact, stale);
        set_modified(&path, stale);
        path
    }

    #[cfg(unix)]
    #[test]
    fn gate_pool_trims_old_incremental_state_to_its_share() {
        let cutoff = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let oldest = "custom/incremental/oldest-hash";
        let older = "x86_64-unknown-linux-gnu/custom/incremental/older-hash";
        let newer = "debug/incremental/newer-hash";
        let current = "debug/incremental/current-hash";
        let protected = [
            "debug/deps",
            "debug/.fingerprint",
            "debug/build/incremental/not-a-crate",
        ];
        for (case, removed) in [
            ("fits", &[][..]),
            ("oldest first", &[oldest][..]),
            ("links across candidates", &[oldest, older][..]),
            ("current state over budget", &[oldest, older, newer][..]),
        ] {
            let root = TempDir::new().unwrap();
            let target = root.path();
            for path in [oldest, older, newer, current].into_iter().chain(protected) {
                let path = target.join(path);
                fs::create_dir_all(path.join("session")).unwrap();
                fs::write(path.join("session/data"), vec![1; 64 * 1024]).unwrap();
            }
            fs::write(
                target.join(oldest).join("session/unique"),
                vec![2; 64 * 1024],
            )
            .unwrap();
            let data = target.join(oldest).join("session/data");
            fs::hard_link(&data, target.join(oldest).join("session/duplicate")).unwrap();
            fs::hard_link(&data, target.join(older).join("session/shared")).unwrap();
            fs::hard_link(&data, target.join(protected[0]).join("session/shared")).unwrap();
            let pair = target.join(older).join("session/data");
            fs::hard_link(&pair, target.join(oldest).join("session/pair")).unwrap();
            for (path, age) in [(oldest, 30), (older, 20), (newer, 10), (current, 0)] {
                set_modified(&target.join(path), cutoff - Duration::from_secs(age));
            }
            let usage = |path: &Path, dedupe_hard_links| {
                super::super::path_usage::measure_path(
                    path,
                    super::super::path_usage::PathUsageOptions {
                        dedupe_hard_links,
                        ..Default::default()
                    },
                )
                .unwrap()
                .usage
                .allocated_bytes
            };
            let before = usage(target, true);
            assert_eq!(
                usage(target, false) - before,
                3 * usage(&data, true) + usage(&pair, true)
            );
            let oldest_reclaimed =
                usage(&target.join(oldest), true) - usage(&data, true) - usage(&pair, true);
            let share = match case {
                "fits" => before,
                "oldest first" => before - oldest_reclaimed,
                "links across candidates" => before - oldest_reclaimed - usage(&pair, true),
                _ => 0,
            };
            let (measured, remaining) =
                gate_pool::incremental::measure_and_trim(target, Some(cutoff), share).unwrap();
            assert_eq!(measured, before, "{case}");
            let remaining = remaining.unwrap();
            assert_eq!(remaining, usage(target, true), "{case}");
            assert_eq!(remaining <= share, share != 0, "{case}");
            for path in [oldest, older, newer, current].into_iter().chain(protected) {
                assert_eq!(
                    target.join(path).exists(),
                    !removed.contains(&path),
                    "{case}: {path}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_preserves_artifacts_and_previous_projection_inodes() {
        use std::os::unix::fs::MetadataExt;
        let root = TempDir::new().unwrap();
        let base = root.path().join("base");
        let private = root.path().join("private");
        fs::create_dir_all(base.join(CACHE_CURRENT)).unwrap();
        fs::create_dir(&private).unwrap();
        fs::write(base.join(CACHE_CURRENT).join("previous"), b"old").unwrap();
        let previous = File::open(base.join(CACHE_CURRENT).join("previous")).unwrap();
        fs::write(private.join("finished"), b"new").unwrap();
        let finished = File::open(private.join("finished")).unwrap();
        publish_cargo_cache(&private, &base, Instant::now() + CARGO_TARGET_LEASE_WAIT).unwrap();
        let projection = base.join(CACHE_CURRENT);
        assert_eq!(fs::read(projection.join("finished")).unwrap(), b"new");
        assert_eq!(
            fs::metadata(projection.join("previous")).unwrap().ino(),
            previous.metadata().unwrap().ino()
        );
        assert_eq!(
            fs::metadata(projection.join("finished")).unwrap().ino(),
            finished.metadata().unwrap().ino()
        );
        assert_eq!(fs::read(private.join("finished")).unwrap(), b"new");
    }

    #[test]
    fn cargo_target_copy_preserves_fingerprint_timestamp_order() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (name, time) in [
            ("dependency", old),
            ("dep-info", old + Duration::from_secs(1)),
        ] {
            let path = source.join(name);
            fs::write(&path, name).unwrap();
            fs::File::open(path).unwrap().set_modified(time).unwrap();
        }
        copy_cargo_cache(&source, &target, CacheTransfer::Copy).unwrap();
        for name in ["dependency", "dep-info"] {
            assert_eq!(
                fs::metadata(target.join(name)).unwrap().modified().unwrap(),
                fs::metadata(source.join(name)).unwrap().modified().unwrap()
            );
        }
        fs::write(target.join("dependency"), "private mutation").unwrap();
        assert_eq!(fs::read(source.join("dependency")).unwrap(), b"dependency");
    }

    #[test]
    fn seed_and_publish_exclude_incremental_state() {
        let root = TempDir::new().unwrap();
        let base = store(root.path(), "gate", 0, Duration::ZERO, SystemTime::now());
        let projection = base.join(CACHE_CURRENT);
        fs::create_dir_all(projection.join("debug/deps")).unwrap();
        fs::create_dir_all(projection.join("debug/incremental/c-1/s-x")).unwrap();
        fs::write(projection.join("debug/deps/a.rlib"), b"a").unwrap();
        fs::write(projection.join("debug/incremental/c-1/s-x/q.bin"), b"old").unwrap();
        let private = root.path().join("private");
        fs::create_dir(&private).unwrap();

        seed_worktree_cargo_target(&base, &private).unwrap();
        assert_eq!(fs::read(private.join("debug/deps/a.rlib")).unwrap(), b"a");
        assert!(!private.join("debug/incremental").exists());

        fs::create_dir_all(private.join("debug/incremental/c-2/s-y")).unwrap();
        fs::write(private.join("debug/incremental/c-2/s-y/q.bin"), b"new").unwrap();
        fs::write(private.join("debug/deps/b.rlib"), b"b").unwrap();
        publish_cargo_cache(&private, &base, Instant::now() + CARGO_TARGET_LEASE_WAIT).unwrap();

        assert_eq!(
            fs::read(projection.join("debug/deps/a.rlib")).unwrap(),
            b"a"
        );
        assert_eq!(
            fs::read(projection.join("debug/deps/b.rlib")).unwrap(),
            b"b"
        );
        assert!(!projection.join("debug/incremental").exists());
        assert_eq!(
            fs::read(private.join("debug/incremental/c-2/s-y/q.bin")).unwrap(),
            b"new"
        );
    }

    #[test]
    fn two_seeds_complete_concurrently_under_a_shared_lock() {
        let root = TempDir::new().unwrap();
        let base = root.path().join("base");
        fs::create_dir_all(base.join(CACHE_CURRENT)).unwrap();
        fs::write(base.join(CACHE_CURRENT).join("artifact"), b"complete").unwrap();
        with_base_store_publication_lock(&base, "test-reader", false, None, || {
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let (send, recv) = std::sync::mpsc::channel();
                for name in ["first", "second"] {
                    let private = root.path().join(name);
                    fs::create_dir(&private).unwrap();
                    let (base, barrier, send) = (&base, &barrier, send.clone());
                    scope.spawn(move || {
                        barrier.wait();
                        seed_worktree_cargo_target(base, &private).unwrap();
                        assert_eq!(fs::read(private.join("artifact")).unwrap(), b"complete");
                        send.send(()).unwrap();
                    });
                }
                // Both seeds must finish while a reader still holds the lock.
                for _ in 0..2 {
                    recv.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            });
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn seed_and_publish_complete_without_a_partial_target() {
        let root = TempDir::new().unwrap();
        let base = root.path().join("base");
        let private = root.path().join("private");
        let seed = root.path().join("seed");
        fs::create_dir_all(base.join(CACHE_CURRENT)).unwrap();
        fs::create_dir(&private).unwrap();
        fs::create_dir(&seed).unwrap();
        for i in 0..128 {
            fs::write(base.join(CACHE_CURRENT).join(i.to_string()), b"old").unwrap();
            fs::write(private.join(i.to_string()), b"new").unwrap();
        }
        std::thread::scope(|scope| {
            let (send, recv) = std::sync::mpsc::channel();
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(base.join(LOCK_FILE))
                .unwrap();
            FileExt::lock_shared(&lock).unwrap();
            scope.spawn(|| {
                publish_cargo_cache(&private, &base, Instant::now() + CARGO_TARGET_LEASE_WAIT)
                    .unwrap()
            });
            let (base, seed) = (&base, &seed);
            scope.spawn(move || {
                seed_worktree_cargo_target(base, seed).unwrap();
                send.send(()).unwrap();
            });
            recv.recv_timeout(Duration::from_secs(5)).unwrap();
            for i in 0..128 {
                assert_eq!(fs::read(seed.join(i.to_string())).unwrap(), b"old");
            }
            FileExt::unlock(&lock).unwrap();
        });
        for i in 0..128 {
            assert_eq!(
                fs::read(base.join(CACHE_CURRENT).join(i.to_string())).unwrap(),
                b"new"
            );
        }
    }

    #[test]
    fn admission_rejects_before_build_and_reports_capacity_and_reclaimable_stores() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let reclaimable = store(root.path(), "reclaimable", 12, Duration::ZERO, now);
        let protected = acquire_shared_cargo_target_in(root.path(), "protected", now).unwrap();
        fs::write(protected.target_dir().join("artifact"), vec![b'x'; 7]).unwrap();
        let retention = crate::defaults::RetentionConfig {
            shared_store_reserve_bytes: 100,
            shared_store_reserve_inodes: 10,
            ..crate::defaults::RetentionConfig::default()
        };

        let error = admit_shared_cargo_target_with_capacity(
            root.path(),
            &retention,
            FilesystemCapacity {
                filesystem: "constrained-test-volume".to_string(),
                available_bytes: 99,
                available_inodes: 9,
            },
        )
        .unwrap_err();

        assert_eq!(error.details["filesystem"], "constrained-test-volume");
        assert_eq!(error.details["reserve_bytes"], 100);
        assert_eq!(error.details["reserve_inodes"], 10);
        assert_eq!(error.details["protected_bytes"], 7);
        assert_eq!(error.details["eligible_reclaimable_bytes"], 12);
        assert_eq!(error.details["caller_owned_bytes"], 0);
        assert_eq!(
            error.details["largest_reclaimable_stores"][0]["path"],
            reclaimable.display().to_string()
        );
        assert_eq!(
            error.details["cleanup_command"],
            "homeboy cleanup --include shared-cargo-targets --apply"
        );
        assert!(protected.target_dir().exists());
    }

    #[test]
    fn admission_does_not_offer_a_noop_apply_for_caller_owned_targets() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let now = SystemTime::now();
        let explicit = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            "generated-target",
            now,
        )
        .unwrap();
        fs::create_dir_all(explicit.target_dir()).unwrap();
        fs::write(explicit.target_dir().join("artifact"), vec![b'x'; 12]).unwrap();
        drop(explicit);

        let retention = crate::defaults::RetentionConfig {
            shared_store_reserve_bytes: 100,
            shared_store_reserve_inodes: 10,
            ..crate::defaults::RetentionConfig::default()
        };
        let error = admit_shared_cargo_target_with_capacity(
            root.path(),
            &retention,
            FilesystemCapacity {
                filesystem: "constrained-test-volume".to_string(),
                available_bytes: 99,
                available_inodes: 9,
            },
        )
        .unwrap_err();

        assert_eq!(error.details["eligible_reclaimable_bytes"], 0);
        assert_eq!(error.details["caller_owned_bytes"], 12);
        assert_eq!(
            error.details["cleanup_command"],
            "homeboy cleanup --include shared-cargo-targets --limit 5"
        );
        assert_eq!(
            error.details["inventory_command"],
            "homeboy cleanup --include shared-cargo-targets --limit 5"
        );
        assert!(error
            .message
            .contains("no eligible Homeboy-managed Cargo store"));
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message.contains("bounded inventory")));
        assert!(source.path().join("generated-target/artifact").exists());
    }

    #[test]
    fn compatibility_identity_reuses_matching_inputs_and_rejects_changes() {
        let workspace = TempDir::new().unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "lock-a").unwrap();
        fs::write(
            workspace.path().join("rust-toolchain.toml"),
            "channel = 'stable'",
        )
        .unwrap();
        let first = cargo_target_compatibility(
            workspace.path(),
            &[
                ("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu"),
                ("RUSTFLAGS", ""),
            ],
        );
        let warm = cargo_target_compatibility(
            workspace.path(),
            &[
                ("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu"),
                ("RUSTFLAGS", ""),
            ],
        );
        assert_eq!(first, warm);
        // A release rewrites Cargo.lock; the warm store must survive it.
        fs::write(workspace.path().join("Cargo.lock"), "lock-b").unwrap();
        assert_eq!(
            first,
            cargo_target_compatibility(
                workspace.path(),
                &[
                    ("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu"),
                    ("RUSTFLAGS", "")
                ],
            )
        );
        fs::write(
            workspace.path().join("rust-toolchain.toml"),
            "channel = 'nightly'",
        )
        .unwrap();
        assert_ne!(
            warm,
            cargo_target_compatibility(
                workspace.path(),
                &[
                    ("CARGO_BUILD_TARGET", "aarch64-apple-darwin"),
                    ("RUSTFLAGS", "-Dwarnings")
                ],
            )
        );
    }

    #[test]
    fn compatibility_collector_uses_effective_environment_and_feature_declarations() {
        let workspace = TempDir::new().unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "lock-a").unwrap();
        let provider_environment = BTreeMap::from([
            (
                "CARGO_BUILD_TARGET".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
            ),
            ("CARGO_PROFILE".to_string(), "release".to_string()),
            ("RUSTFLAGS".to_string(), "-Dwarnings".to_string()),
            (
                "HOMEBOY_CARGO_FEATURES".to_string(),
                "server,metrics".to_string(),
            ),
            ("UNRELATED".to_string(), "ignored".to_string()),
        ]);
        let gate_environment = provider_environment.clone();

        let provider =
            cargo_target_compatibility_for_environment(workspace.path(), &provider_environment);
        let gate = cargo_target_compatibility_for_environment(workspace.path(), &gate_environment);
        assert_eq!(
            provider, gate,
            "the same effective child environment reuses the store"
        );

        let mut incompatible = gate_environment;
        incompatible.insert("HOMEBOY_CARGO_FEATURES".to_string(), "server".to_string());
        assert_ne!(
            provider,
            cargo_target_compatibility_for_environment(workspace.path(), &incompatible),
            "feature declarations are a cache compatibility boundary"
        );
    }

    #[test]
    fn provider_retry_controller_matrix_reuses_one_durable_lease() {
        let root = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "lock-a").unwrap();
        let environment = BTreeMap::from([(
            "CARGO_BUILD_TARGET".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        )]);
        let compatibility =
            cargo_target_compatibility_for_environment(workspace.path(), &environment);
        let provider = acquire_shared_cargo_target_in(
            root.path(),
            &format!("agent-task-cargo:{}", compatibility.identity()),
            SystemTime::now(),
        )
        .unwrap();
        let target = provider.target_dir().to_path_buf();
        fs::write(target.join("provider-artifact"), "warm output").unwrap();
        assert!(
            target.join(LEASE_FILE).is_file(),
            "provider holds the live lease"
        );

        let retry = acquire_shared_cargo_target_in(
            root.path(),
            &format!("agent-task-cargo:{}", compatibility.identity()),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(retry.target_dir(), target, "retry observes provider output");
        assert!(retry.target_dir().join("provider-artifact").is_file());

        let controller = acquire_shared_cargo_target_in(
            root.path(),
            &format!("agent-task-cargo:{}", compatibility.identity()),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(
            controller.target_dir(),
            target,
            "controller gate reuses retry target"
        );
        drop(provider);
        drop(retry);
        assert!(
            target.join(LEASE_FILE).is_file(),
            "controller keeps the lease durable"
        );
        drop(controller);
        assert!(
            !target.join(LEASE_FILE).exists(),
            "terminal controller release clears liveness"
        );
    }

    fn cargo_target_compatibility_for_environment(
        source_path: &Path,
        environment: &BTreeMap<String, String>,
    ) -> CargoTargetCompatibility {
        let declared = environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<_>>();
        cargo_target_compatibility(source_path, &declared)
    }

    #[test]
    fn capacity_breach_runs_one_bounded_retention_pass_then_admits_only_after_recovery() {
        let root = TempDir::new().unwrap();
        let retention = crate::defaults::RetentionConfig {
            shared_store_reserve_bytes: 100,
            ..crate::defaults::RetentionConfig::default()
        };
        let mut passes = 0;

        let error = admit_shared_cargo_target_after_bounded_retention(
            root.path(),
            &retention,
            FilesystemCapacity {
                filesystem: "constrained-test-volume".to_string(),
                available_bytes: 99,
                available_inodes: u64::MAX,
            },
            || {
                passes += 1;
                Ok(FilesystemCapacity {
                    filesystem: "constrained-test-volume".to_string(),
                    available_bytes: 99,
                    available_inodes: u64::MAX,
                })
            },
        )
        .expect_err("admission must still refuse when bounded retention cannot recover reserve");

        assert_eq!(passes, 1, "one admission performs one bounded pass");
        assert_eq!(error.details["reserve_bytes"], 100);

        let mut passes = 0;
        admit_shared_cargo_target_after_bounded_retention(
            root.path(),
            &retention,
            FilesystemCapacity {
                filesystem: "constrained-test-volume".to_string(),
                available_bytes: 99,
                available_inodes: u64::MAX,
            },
            || {
                passes += 1;
                Ok(FilesystemCapacity {
                    filesystem: "constrained-test-volume".to_string(),
                    available_bytes: 100,
                    available_inodes: u64::MAX,
                })
            },
        )
        .expect("re-measured capacity above reserve admits the build");
        assert_eq!(passes, 1, "admission remains bounded to one retention pass");
    }

    #[test]
    fn configured_root_is_the_root_used_for_admission() {
        let configured = TempDir::new().unwrap();
        let root = resolve_shared_cargo_target_root(None, configured.path().to_str()).unwrap();
        let retention = crate::defaults::RetentionConfig {
            shared_store_reserve_bytes: 1,
            ..crate::defaults::RetentionConfig::default()
        };

        let error = admit_shared_cargo_target_with_capacity(
            &root,
            &retention,
            FilesystemCapacity {
                filesystem: "configured-volume".to_string(),
                available_bytes: 0,
                available_inodes: u64::MAX,
            },
        )
        .unwrap_err();

        assert_eq!(root, configured.path());
        assert_eq!(error.details["id"], configured.path().display().to_string());
        assert_eq!(error.details["filesystem"], "configured-volume");
    }
    fn set_modified(path: &Path, modified: SystemTime) {
        File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }
    #[test]
    fn cleanup_reclaims_worktree_private_targets_after_their_leases_release() {
        let root = TempDir::new().unwrap();
        let worktree = TempDir::new().unwrap();
        fs::write(worktree.path().join("Cargo.lock"), "lock-a").unwrap();
        let compatibility = cargo_target_compatibility(worktree.path(), &[]);
        let target = acquire_managed_cargo_target_for_compatibility_in(
            root.path(),
            "gate",
            worktree.path(),
            &compatibility,
        )
        .unwrap();
        let target_path = target.target_dir().to_path_buf();
        fs::write(target_path.join("artifact"), b"payload").unwrap();
        drop(target);

        let now = SystemTime::now();
        write_last_used(
            &target_path,
            now.checked_sub(Duration::from_secs(61)).unwrap(),
        )
        .unwrap();
        let mut cleanup_options = options(root.path(), true, now);
        cleanup_options.max_bytes = 100;
        let output = cleanup_shared_cargo_targets(cleanup_options).unwrap();

        assert_eq!(output.applied_count, 1);
        assert!(!target_path.exists());
    }

    /// Extra-Chill/homeboy#15474: one multi-GB store per identity and run
    /// accumulated with no retention. Eviction keeps the current stores and
    /// the most recently used idle ones, by the last-used sidecar.
    #[test]
    fn eviction_keeps_current_and_most_recent_stores() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let current = store(root.path(), "current", 1, Duration::from_secs(500), now);
        let newest = store(root.path(), "newest", 1, Duration::from_secs(50), now);
        let recent = store(root.path(), "recent", 1, Duration::from_secs(100), now);
        let old = store(root.path(), "old", 1, Duration::from_secs(200), now);
        let older = store(root.path(), "older", 1, Duration::from_secs(300), now);

        let mut removed = evict_stale_shared_cargo_targets(
            root.path(),
            &[current.as_path()],
            2,
            now,
            Duration::from_secs(3600),
        )
        .unwrap();
        removed.sort();
        let mut expected = vec![old.clone(), older.clone()];
        expected.sort();

        assert_eq!(removed, expected);
        for kept in [&current, &newest, &recent] {
            assert!(kept.is_dir(), "{} was removed", kept.display());
        }
        assert!(!old.exists() && !older.exists());
    }

    #[test]
    fn finished_single_use_targets_do_not_evict_the_warm_gate_pool() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let warm_age = Duration::from_secs(100);
        let recent_age = Duration::from_secs(10);
        let warm = [
            "agent-task-gate:gate-pool-v3:identity:0",
            "agent-task-gate:gate-pool-v3:identity:1",
            "agent-task:identity",
        ]
        .map(|owner| store(root.path(), owner, 1, warm_age, now));
        let finished = ["agent-task-gate:run:1:2:3", "agent-task:identity:run:1:2:4"]
            .map(|owner| store(root.path(), owner, 1, recent_age, now));
        let active =
            acquire_shared_cargo_target_in(root.path(), "agent-task-gate:run:1:2:5", now).unwrap();
        fs::remove_file(active.target_dir().join(LEASE_FILE)).unwrap();
        let fresh = store(root.path(), "agent-task-gate:run:1:2:6", 1, recent_age, now);
        fs::write(fresh.join(LEASE_FILE), b"lease").unwrap();

        retain_recent_shared_cargo_targets(root.path(), &[]);

        for path in &warm {
            assert!(path.is_dir(), "warm store {} was removed", path.display());
        }
        for path in &finished {
            assert!(
                !path.exists(),
                "finished run {} was retained",
                path.display()
            );
        }
        assert!(active.target_dir().is_dir(), "locked run was removed");
        assert!(fresh.is_dir(), "run with a fresh lease was removed");
    }

    /// A leased store, and a base store whose run-private store is leased,
    /// are in use however old their last use is.
    #[test]
    fn eviction_never_removes_a_leased_store_or_the_base_of_a_live_run() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let ancient = now.checked_sub(Duration::from_secs(10_000)).unwrap();
        let leased = acquire_shared_cargo_target_in(root.path(), "leased", ancient).unwrap();
        let base = store(
            root.path(),
            "gate:identity",
            1,
            Duration::from_secs(9_000),
            now,
        );
        let run = acquire_shared_cargo_target_in(root.path(), "gate:identity:run:1:2:3", ancient)
            .unwrap();
        let stale = store(root.path(), "stale", 1, Duration::from_secs(100), now);

        let removed =
            evict_stale_shared_cargo_targets(root.path(), &[], 0, now, Duration::from_secs(3600))
                .unwrap();

        assert_eq!(removed, vec![stale.clone()]);
        assert!(leased.target_dir().is_dir(), "leased store was removed");
        assert!(run.target_dir().is_dir(), "live run store was removed");
        assert!(base.is_dir(), "base of a live run was removed");

        drop(run);
        drop(leased);
        let mut removed =
            evict_stale_shared_cargo_targets(root.path(), &[], 0, now, Duration::from_secs(3600))
                .unwrap();
        removed.sort();
        assert_eq!(removed.len(), 3, "released stores become evictable");
        assert!(!base.exists());
    }

    #[test]
    fn independent_worktrees_hold_distinct_private_target_locks_concurrently() {
        let root = TempDir::new().unwrap();
        let first_worktree = TempDir::new().unwrap();
        let second_worktree = TempDir::new().unwrap();
        for worktree in [&first_worktree, &second_worktree] {
            fs::write(worktree.path().join("Cargo.lock"), "lock-a").unwrap();
        }
        let compatibility = cargo_target_compatibility(first_worktree.path(), &[]);
        let barrier = std::sync::Barrier::new(2);
        let targets = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "gate",
                    first_worktree.path(),
                    &compatibility,
                )
                .unwrap()
            });
            let second = scope.spawn(|| {
                barrier.wait();
                acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "gate",
                    second_worktree.path(),
                    &compatibility,
                )
                .unwrap()
            });
            (first.join().unwrap(), second.join().unwrap())
        });

        assert_ne!(targets.0.target_dir(), targets.1.target_dir());
        assert!(targets.0.target_dir().join(LOCK_FILE).is_file());
        assert!(targets.1.target_dir().join(LOCK_FILE).is_file());
    }

    #[test]
    fn concurrent_runner_refresh_builds_use_isolated_targets_and_publish_warmth() {
        let root = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "lock-a").unwrap();
        let compatibility = cargo_target_compatibility(workspace.path(), &[]);
        let barrier = std::sync::Barrier::new(2);
        let targets = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let target = acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "runner-refresh:runner-a",
                    workspace.path(),
                    &compatibility,
                )
                .unwrap();
                barrier.wait();
                fs::write(target.target_dir().join("runner-a-artifact"), b"a").unwrap();
                target.target_dir().to_path_buf()
            });
            let second = scope.spawn(|| {
                let target = acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "runner-refresh:runner-a",
                    workspace.path(),
                    &compatibility,
                )
                .unwrap();
                barrier.wait();
                fs::write(target.target_dir().join("runner-b-artifact"), b"b").unwrap();
                target.target_dir().to_path_buf()
            });
            (first.join().unwrap(), second.join().unwrap())
        });

        assert_ne!(targets.0, targets.1, "refreshes must not share Cargo locks");
        let base = shared_store_dir(
            root.path(),
            &format!("runner-refresh:runner-a:{}", compatibility.identity()),
        );
        let projection = cache_projection(&base);
        assert!(projection.join("runner-a-artifact").exists());
        assert!(projection.join("runner-b-artifact").exists());
    }

    #[test]
    fn publish_recreates_base_store_reclaimed_during_run() {
        let root = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "lock-a").unwrap();
        let compatibility = cargo_target_compatibility(workspace.path(), &[]);
        let mut target = acquire_managed_cargo_target_for_compatibility_in(
            root.path(),
            "cook",
            workspace.path(),
            &compatibility,
        )
        .unwrap();
        fs::write(target.target_dir().join("artifact"), b"warm").unwrap();
        let base = shared_store_dir(root.path(), &format!("cook:{}", compatibility.identity()));
        assert!(base.is_dir());

        // Retention reclaims the base store while the run is still compiling.
        fs::remove_dir_all(&base).unwrap();

        target.publish().unwrap();
        assert!(base.is_dir());
        assert!(cache_projection(&base).join("artifact").exists());
    }

    #[test]
    fn warmed_cache_concurrent_real_builds_publish_complete_cargo_state() {
        let root = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        fs::write(
            workspace.path().join("Cargo.toml"),
            "[package]\nname = \"warmed-cache-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(workspace.path().join("src/lib.rs"), "pub fn fixture() {}\n").unwrap();
        fs::write(workspace.path().join("Cargo.lock"), "").unwrap();
        let compatibility = cargo_target_compatibility(workspace.path(), &[]);

        let warm = acquire_managed_cargo_target_for_compatibility_in(
            root.path(),
            "gate",
            workspace.path(),
            &compatibility,
        )
        .unwrap();
        cargo_build(workspace.path(), warm.target_dir());
        drop(warm);

        let base = shared_store_dir(root.path(), &format!("gate:{}", compatibility.identity()));
        let projection = cache_projection(&base);
        let immutable = first_regular_file(&projection.join("debug/deps"))
            .expect("warm build should promote a reusable Cargo artifact");
        let immutable_relative = immutable
            .strip_prefix(&projection)
            .expect("warm artifact lives in the shared base")
            .to_path_buf();
        assert!(
            projection.join("debug/.fingerprint").is_dir(),
            "promotion retains Cargo's real fingerprint warmth"
        );
        for path in [
            projection.join("debug/.cargo-lock"),
            projection.join("debug/.fingerprint/state"),
            projection.join("debug/incremental/state"),
            projection.join(".rustc_info.json"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"mutable").unwrap();
        }

        let barrier = std::sync::Barrier::new(2);
        let targets = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let target = acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "gate",
                    workspace.path(),
                    &compatibility,
                )
                .unwrap();
                assert_seed_is_immutable(&target, &immutable, &immutable_relative);
                barrier.wait();
                cargo_build(workspace.path(), target.target_dir());
                target.target_dir().to_path_buf()
            });
            let second = scope.spawn(|| {
                let target = acquire_managed_cargo_target_for_compatibility_in(
                    root.path(),
                    "gate",
                    workspace.path(),
                    &compatibility,
                )
                .unwrap();
                assert_seed_is_immutable(&target, &immutable, &immutable_relative);
                barrier.wait();
                cargo_build(workspace.path(), target.target_dir());
                target.target_dir().to_path_buf()
            });
            (first.join().unwrap(), second.join().unwrap())
        });

        assert_ne!(targets.0, targets.1);
        assert!(targets.0.join("debug").is_dir());
        assert!(targets.1.join("debug").is_dir());
        for path in [
            projection.join("debug/.cargo-lock"),
            projection.join(".rustc_info.json"),
            projection.join("debug/incremental"),
        ] {
            assert!(
                !path.exists(),
                "mutable Cargo coordination state is never republished: {}",
                path.display()
            );
        }
        for path in [projection.join("debug/.fingerprint/state")] {
            assert!(
                path.exists(),
                "Cargo warmth state is retained: {}",
                path.display()
            );
        }
    }

    fn cargo_build(workspace: &Path, target: &Path) {
        assert!(
            std::process::Command::new("cargo")
                .args(["build", "--quiet"])
                .current_dir(workspace)
                .env("CARGO_TARGET_DIR", target)
                .status()
                .unwrap()
                .success(),
            "fixture Cargo build should succeed"
        );
    }

    fn first_regular_file(path: &Path) -> Option<PathBuf> {
        for entry in fs::read_dir(path).ok()?.flatten() {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).ok()?;
            if metadata.is_file() {
                return Some(path);
            }
            if metadata.is_dir() {
                if let Some(file) = first_regular_file(&path) {
                    return Some(file);
                }
            }
        }
        None
    }

    fn assert_seed_is_immutable(
        target: &ManagedCargoTarget,
        base_artifact: &Path,
        artifact_relative: &Path,
    ) {
        let private_artifact = target.target_dir().join(artifact_relative);
        assert_eq!(
            fs::read(&private_artifact).unwrap(),
            fs::read(base_artifact).unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            assert_ne!(
                fs::metadata(base_artifact).unwrap().ino(),
                fs::metadata(&private_artifact).unwrap().ino(),
                "warm artifacts must be copied, never hard-linked"
            );
        }
        for state in ["debug/.cargo-lock", ".rustc_info.json", "debug/incremental"] {
            assert!(
                !target.target_dir().join(state).exists(),
                "Cargo coordination state must not be seeded: {state}"
            );
        }
        for state in ["debug/.fingerprint/state"] {
            assert!(
                target.target_dir().join(state).exists(),
                "Cargo warmth state must be seeded: {state}"
            );
        }
    }

    #[test]
    fn shared_lease_wait_is_bounded_cancellable_and_actionable() {
        let root = TempDir::new().unwrap();
        let owner = "contended";
        let lease = acquire_shared_cargo_target_in(root.path(), owner, SystemTime::now()).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lease.target_dir().join(LOCK_FILE))
            .unwrap();
        drop(lease);
        FileExt::lock_exclusive(&lock).unwrap();

        let timeout = match acquire_shared_cargo_target_in_until(
            root.path(),
            owner,
            SystemTime::now(),
            Instant::now() + Duration::from_millis(10),
            || false,
        ) {
            Ok(_) => panic!("exclusive holder must bound shared lease waiting"),
            Err(error) => error,
        };
        assert_eq!(timeout.details["reason"], "deadline_exhausted");
        assert_eq!(timeout.details["owner"], owner);
        assert!(timeout.retryable == Some(true));
        assert!(!timeout.hints.is_empty());

        let cancelled = match acquire_shared_cargo_target_in_until(
            root.path(),
            owner,
            SystemTime::now(),
            Instant::now() + Duration::from_secs(1),
            || true,
        ) {
            Ok(_) => panic!("cancelled wait must not sleep behind a lease"),
            Err(error) => error,
        };
        assert_eq!(cancelled.details["reason"], "cancelled");
    }

    #[test]
    fn managed_target_starts_cold_when_publication_lock_deadline_exhausted() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("source");
        let compatibility = cargo_target_compatibility(&source, &[]);
        let base = shared_store_dir(root.path(), &format!("gate:{}", compatibility.identity()));
        fs::create_dir_all(base.join(CACHE_CURRENT)).unwrap();
        fs::write(base.join(CACHE_CURRENT).join("warm-artifact"), b"warm").unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(LOCK_FILE))
            .unwrap();
        FileExt::lock_exclusive(&lock).unwrap();

        let mut target = acquire_managed_cargo_target_for_compatibility_in_until(
            root.path(),
            "gate",
            &source,
            &compatibility,
            Instant::now() + Duration::from_millis(10),
        )
        .unwrap();

        assert_ne!(target.target_dir(), base);
        assert_eq!(target.resolution(), "isolated");
        assert!(!target.target_dir().join("warm-artifact").exists());
        assert!(target._lease.is_some());
        fs::write(target.target_dir().join("cold-artifact"), b"cold").unwrap();
        FileExt::unlock(&lock).unwrap();
        target.publish().unwrap();
        assert_eq!(
            fs::read(base.join(CACHE_CURRENT).join("cold-artifact")).unwrap(),
            b"cold"
        );
    }

    #[test]
    fn publication_lock_contention_skips_warmth_and_keeps_the_run_result() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("source");
        let compatibility = cargo_target_compatibility(&source, &[]);
        let base = shared_store_dir(root.path(), &format!("gate:{}", compatibility.identity()));
        fs::create_dir_all(base.join(CACHE_CURRENT)).unwrap();
        fs::write(base.join(CACHE_CURRENT).join("warm-artifact"), b"warm").unwrap();
        let mut target = acquire_managed_cargo_target_for_compatibility_in_until(
            root.path(),
            "gate",
            &source,
            &compatibility,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        fs::write(target.target_dir().join("run-artifact"), b"run").unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(LOCK_FILE))
            .unwrap();
        FileExt::lock_exclusive(&lock).unwrap();

        // A held publication lock must not turn a finished run into a failure.
        target
            .publish_until(Instant::now() + Duration::from_millis(10))
            .unwrap();

        FileExt::unlock(&lock).unwrap();
        assert!(!base.join(CACHE_CURRENT).join("run-artifact").exists());
        assert_eq!(
            fs::read(base.join(CACHE_CURRENT).join("warm-artifact")).unwrap(),
            b"warm"
        );
        assert!(fs::read_dir(&base).unwrap().flatten().all(|entry| !entry
            .file_name()
            .to_string_lossy()
            .starts_with(CACHE_STAGING_PREFIX)));
    }

    #[test]
    fn publication_lock_contention_reports_durable_holder_and_progress() {
        let root = TempDir::new().unwrap();
        let base = shared_store_dir(root.path(), "warm-cache-base");
        fs::create_dir_all(&base).unwrap();
        write_lifecycle(
            &base,
            Some("warm-cache-publication:runner-refresh:42"),
            SystemTime::now(),
        )
        .unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(LOCK_FILE))
            .unwrap();
        FileExt::lock_exclusive(&lock).unwrap();

        let error = with_base_store_publication_lock(
            &base,
            "warm-cache-seed:runner-refresh:99",
            true,
            Some(Instant::now() + Duration::from_millis(10)),
            || Ok(()),
        )
        .unwrap_err();

        assert_eq!(error.details["reason"], "deadline_exhausted");
        assert_eq!(
            error.details["holder_owner"],
            "warm-cache-publication:runner-refresh:42"
        );
        assert_eq!(
            error.details["waiting_owner"],
            "warm-cache-seed:runner-refresh:99"
        );
        assert!(error.details["waited_ms"].as_u64().unwrap_or_default() >= 10);
        assert!(
            error.details["queue"]["contention_polls"]
                .as_u64()
                .unwrap_or_default()
                > 0
        );
        assert_eq!(error.details["progress"]["holder_lease_present"], true);
        assert!(error.details["progress"]["holder_lease_age_ms"].is_number());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn gate_pool_restores_interrupted_sources_and_excludes_them_from_cleanup() {
        crate::test_support::with_isolated_home(|home| {
            let home = home.path();
            let root = home.canonicalize().unwrap().join("cargo-pool");
            let _root = crate::test_support::EnvVarGuard::set(HOMEBOY_CARGO_TARGET_ROOT_ENV, &root);
            let mut config = crate::defaults::HomeboyConfig::default();
            config.retention.shared_store_reserve_bytes = 0;
            config.retention.shared_store_reserve_inodes = 0;
            crate::defaults::save_config(&config).unwrap();
            let first = home.join("first");
            let next = home.join("next");
            for workspace in [&first, &next] {
                fs::create_dir(workspace).unwrap();
                homeboy_test_support::git::init(workspace);
                homeboy_test_support::git::run(
                    workspace,
                    &[
                        "remote",
                        "add",
                        "origin",
                        "https://example.invalid/gate-pool",
                    ],
                );
                homeboy_test_support::git::commit_file(
                    workspace,
                    "payload",
                    &"a".repeat(128 * 1024),
                    "candidate",
                );
            }
            let acquire = |workspace: &Path| {
                acquire_gate_cargo_target(
                    "recovery-fixture",
                    workspace,
                    &BTreeMap::new(),
                    Some(workspace),
                )
                .unwrap()
            };
            for outcome in ["interrupt", "pruned", "panic"] {
                let mut target = acquire(&first);
                assert_eq!(target.resolution(), "pooled");
                let source = target.gate_source_dir().unwrap().to_owned();
                let slot = source.parent().unwrap();
                assert_eq!(first.canonicalize().unwrap(), source);
                assert!(path_size(slot).unwrap() < 128 * 1024);
                let cleanup = || {
                    let mut opts = options(&root, true, SystemTime::now());
                    opts.older_than = Duration::ZERO;
                    opts.max_bytes = 0;
                    cleanup_shared_cargo_targets(opts).unwrap();
                    assert!(source.join("payload").is_file());
                };
                cleanup();
                if outcome == "panic" {
                    assert!(std::panic::catch_unwind(move || {
                        let _target = target;
                        panic!("fixture gate panicked");
                    })
                    .is_err());
                } else {
                    // Simulate process death: the OS releases both locks, but
                    // the guard has no opportunity to undo the exchange.
                    std::mem::forget(target.gate_source.take());
                    drop(target);
                    cleanup();
                    if outcome == "pruned" {
                        fs::remove_file(&first).unwrap();
                    }
                    let next = acquire(&next);
                    assert_eq!(next.gate_source_dir(), Some(source.as_path()));
                    drop(next);
                    if outcome == "pruned" {
                        assert!(!first.exists());
                        homeboy_test_support::git::run(
                            home,
                            &["clone", "-q", "--no-hardlinks", "next", "first"],
                        );
                        homeboy_test_support::git::run(
                            &first,
                            &[
                                "remote",
                                "set-url",
                                "origin",
                                "https://example.invalid/gate-pool",
                            ],
                        );
                    }
                }
                assert!(first.symlink_metadata().unwrap().is_dir());
                assert!(first.join("payload").is_file());
                assert!(!source.exists());
            }
            let linked = home.join("linked");
            homeboy_test_support::git::run(
                &first,
                &["worktree", "add", "--detach", linked.to_str().unwrap()],
            );
            let target = acquire(&linked);
            assert_eq!(target.resolution(), "isolated");
            assert!(linked.symlink_metadata().unwrap().is_dir());
            assert!(linked.join(".git").is_file());
        });
    }

    #[test]
    fn concurrent_cleanup_cannot_reclaim_a_live_build_lease() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let lease = acquire_shared_cargo_target_in(root.path(), "active", now).unwrap();
        fs::write(lease.target_dir().join("artifact"), b"payload").unwrap();
        let mut opts = options(root.path(), true, now);
        opts.older_than = Duration::ZERO;
        opts.max_bytes = 0;
        let cleanup = std::thread::spawn(move || cleanup_shared_cargo_targets(opts));
        let output = cleanup.join().unwrap().unwrap();
        assert_eq!(output.applied_count, 0);
        assert_eq!(output.retained_by_reason["active lease"], 1);
        assert!(lease.target_dir().join("artifact").exists());
        drop(lease);
    }
    #[test]
    fn stale_store_is_reclaimed_and_retry_is_idempotent() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let stale = store(root.path(), "stale", 3, Duration::from_secs(61), now);
        let mut opts = options(root.path(), true, now);
        opts.max_bytes = 100;
        assert_eq!(
            cleanup_shared_cargo_targets(opts.clone())
                .unwrap()
                .applied_count,
            1
        );
        assert!(!stale.exists());
        assert_eq!(cleanup_shared_cargo_targets(opts).unwrap().applied_count, 0);
    }
    #[test]
    fn reserve_pressure_reclaims_only_enough_fresh_unleased_stores() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let larger = store(root.path(), "larger", 7, Duration::from_secs(1), now);
        let smaller = store(root.path(), "smaller", 5, Duration::ZERO, now);
        let mut opts = options(root.path(), false, now);
        opts.max_bytes = 100;

        let output =
            super::cleanup_shared_cargo_targets_with_reserve_deficit(opts, Some(6)).unwrap();

        assert_eq!(output.candidate_count, 1);
        assert_eq!(output.applied_count, 0);
        assert_eq!(output.candidates[0].size_bytes, 7);
        assert_eq!(
            output.candidates[0].reasons.last().unwrap(),
            "capacity_reserve"
        );
        assert!(larger.exists());
        assert!(smaller.exists());
    }
    #[test]
    fn large_inventory_returns_bounded_page_with_cursor() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        for index in 0..20 {
            store(
                root.path(),
                &format!("store-{index}"),
                2,
                Duration::from_secs(61 + index),
                now,
            );
        }
        let mut opts = options(root.path(), false, now);
        opts.limit = 3;
        opts.max_bytes = 100;
        let output = cleanup_shared_cargo_targets(opts).unwrap();
        assert_eq!(output.candidates.len(), 3);
        assert!(output.continuation_required);
        assert!(output.next_cursor.is_some());
        assert!(output.next_command.as_deref().unwrap().contains("--cursor"));
    }

    #[test]
    fn cleanup_only_reclaims_idle_metadata_less_shared_targets() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let idle = unmanaged_store(root.path(), now, "component-b706ed1ffed4");
        let locked = unmanaged_store(root.path(), now, "locked");
        let lock = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(locked.join(LOCK_FILE))
            .unwrap();
        FileExt::lock_shared(&lock).unwrap();
        set_modified(&locked, now - Duration::from_secs(61));
        let leased = unmanaged_store(root.path(), now, "leased");
        fs::write(leased.join(LEASE_FILE), "lease").unwrap();
        set_modified(&leased, now - Duration::from_secs(61));
        let recent = unmanaged_store(root.path(), now, "recent");
        set_modified(&recent.join("artifact"), now);
        #[cfg(unix)]
        let cargo_locked = {
            let target = unmanaged_store(root.path(), now, "cargo-locked");
            let lock_path = target.join(".cargo-lock");
            let lock = File::create(&lock_path).unwrap();
            FileExt::lock_exclusive(&lock).unwrap();
            for path in [&target, &lock_path] {
                set_modified(path, now - Duration::from_secs(61));
            }
            (target, lock)
        };
        #[cfg(unix)]
        std::os::unix::fs::symlink("locked", root.path().join("linked")).unwrap();

        for apply in [false, true] {
            let mut opts = options(root.path(), apply, now);
            opts.max_bytes = 0;
            let output =
                super::cleanup_shared_cargo_targets_with_reserve_deficit(opts, Some(100)).unwrap();
            assert_eq!(output.candidate_count, 1);
            assert_eq!(output.candidates[0].path, idle.to_string_lossy());
            assert_eq!(output.candidates[0].size_bytes, 7);
            assert_eq!(output.applied_count, usize::from(apply));
            assert_eq!(
                output.retained_by_reason["active lease"],
                if cfg!(unix) { 3 } else { 2 }
            );
            assert_eq!(output.retained_by_reason["within age and size budget"], 1);
            #[cfg(unix)]
            {
                assert_eq!(output.retained_by_reason["direct-child symlink"], 1);
                assert!(cargo_locked.0.is_dir());
            }
            assert_eq!(idle.exists(), !apply);
            assert!(!idle.join(LOCK_FILE).exists());
            assert!(locked.is_dir() && leased.is_dir() && recent.is_dir());
        }
    }

    #[test]
    fn explicit_target_inside_shared_root_stays_caller_owned() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let target = unmanaged_store(root.path(), now, "caller-target");
        let explicit = acquire_explicit_cargo_target_in(
            root.path(),
            "caller",
            root.path(),
            target.to_str().unwrap(),
            now,
        )
        .unwrap();
        let output = cleanup_shared_cargo_targets(options(root.path(), true, now)).unwrap();
        assert_eq!(output.candidate_count, 0);
        assert!(explicit.target_dir().join("artifact").is_file());
    }

    #[test]
    fn mtime_candidate_is_revalidated_before_removal() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        let target = unmanaged_store(root.path(), now, "legacy");
        let opts = options(root.path(), false, now);
        assert_eq!(
            cleanup_shared_cargo_targets(opts.clone())
                .unwrap()
                .candidate_count,
            1
        );
        set_modified(&target.join("artifact"), now);
        assert!(matches!(
            remove_store_if_unleased(&target, now, opts.lease_ttl, Some(opts.older_than)).unwrap(),
            RemoveOutcome::NoLongerIdle
        ));
        assert!(target.join("artifact").is_file());
    }

    #[test]
    fn apply_continuation_quotes_unsafe_cursor() {
        let root = TempDir::new().unwrap();
        let now = SystemTime::now();
        for owner in ["one space", "two'quote"] {
            store(root.path(), owner, 2, Duration::from_secs(61), now);
        }
        let mut options = options(root.path(), true, now);
        options.limit = 1;
        options.max_bytes = 100;
        let output = cleanup_shared_cargo_targets(options).unwrap();
        let command = output.next_command.unwrap();
        assert!(command.contains("--apply"));
        assert!(command.contains("--cursor '"));
    }

    #[test]
    fn explicit_target_registry_keeps_concurrent_holders_live_without_adopting_the_target() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let now = SystemTime::now();
        fs::write(source.path().join("Cargo.toml"), "[package]").unwrap();
        let first = acquire_explicit_cargo_target_in(
            root.path(),
            "isolated",
            source.path(),
            "generated-target",
            now,
        )
        .unwrap();
        fs::create_dir_all(first.target_dir()).unwrap();
        fs::write(first.target_dir().join("artifact"), b"payload").unwrap();
        assert_eq!(first.target_dir(), source.path().join("generated-target"));
        assert!(!first.target_dir().join(LEASE_FILE).exists());

        let second = acquire_explicit_cargo_target_in(
            root.path(),
            "compatibility",
            source.path(),
            "generated-target",
            now,
        )
        .unwrap();
        assert_eq!(second.target_dir(), first.target_dir());
        let active = inventory(
            root.path(),
            now,
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path, first.target_dir().display().to_string());
        assert_eq!(active[0].size_bytes, 7);
        assert!(active[0]
            .reasons
            .iter()
            .any(|reason| reason == "active_lease"));
        assert!(active[0]
            .reasons
            .iter()
            .any(|reason| reason == &format!("skipped:{CALLER_OWNED_EXPLICIT_TARGET}")));

        drop(first);
        assert!(inventory(
            root.path(),
            now,
            Duration::from_secs(60),
            Duration::from_secs(60)
        )
        .unwrap()[0]
            .reasons
            .iter()
            .any(|reason| reason == "active_lease"));
        drop(second);

        let registry = fs::read_dir(root.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        write_last_used(&registry, now.checked_sub(Duration::from_secs(61)).unwrap()).unwrap();
        let mut cleanup_options = options(root.path(), false, now);
        cleanup_options.max_bytes = 0;
        let dry_run = cleanup_shared_cargo_targets(cleanup_options.clone()).unwrap();
        assert_eq!(dry_run.candidate_count, 0);
        assert!(source.path().join("generated-target/artifact").exists());
        cleanup_options.apply = true;
        let output = cleanup_shared_cargo_targets(cleanup_options).unwrap();
        assert_eq!(output.applied_count, 0);
        assert_eq!(output.candidate_count, 0);
        assert_eq!(output.retained_by_reason[CALLER_OWNED_EXPLICIT_TARGET], 1);
        assert!(source.path().join("Cargo.toml").exists());
        assert!(source.path().join("generated-target/artifact").exists());
    }

    #[test]
    fn explicit_source_and_absolute_targets_are_reported_but_never_removed_in_a_mixed_apply() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let absolute = TempDir::new().unwrap();
        let now = SystemTime::now();
        fs::write(source.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(absolute.path().join("artifact"), b"payload").unwrap();
        let source_target =
            acquire_explicit_cargo_target_in(root.path(), "isolated", source.path(), ".", now)
                .unwrap();
        let empty_target = acquire_explicit_cargo_target_in(
            root.path(),
            "isolated",
            source.path(),
            "empty-generated-target",
            now,
        )
        .unwrap();
        fs::create_dir_all(empty_target.target_dir()).unwrap();
        let absolute_target = acquire_explicit_cargo_target_in(
            root.path(),
            "compatibility",
            source.path(),
            &absolute.path().display().to_string(),
            now,
        )
        .unwrap();
        assert_eq!(source_target.target_dir(), &source.path().join("."));
        assert_eq!(absolute_target.target_dir(), absolute.path());
        assert_eq!(
            empty_target.target_dir(),
            &source.path().join("empty-generated-target")
        );
        drop(source_target);
        drop(empty_target);
        drop(absolute_target);
        for entry in fs::read_dir(root.path()).unwrap() {
            write_last_used(
                &entry.unwrap().path(),
                now.checked_sub(Duration::from_secs(61)).unwrap(),
            )
            .unwrap();
        }
        let stale = store(root.path(), "managed", 3, Duration::from_secs(61), now);
        let mut cleanup_options = options(root.path(), true, now);
        cleanup_options.max_bytes = 100;
        let output = cleanup_shared_cargo_targets(cleanup_options).unwrap();
        assert_eq!(output.applied_count, 1);
        assert_eq!(output.inventory_bytes, 19);
        assert_eq!(output.storage.managed_bytes, 0);
        assert_eq!(output.storage.protected_bytes, 0);
        assert!(!stale.exists());
        assert!(source.path().join("Cargo.toml").exists());
        assert!(absolute.path().join("artifact").exists());
    }

    /// Extra-Chill/homeboy#16187: Cargo output that strayed into an
    /// explicit-target registration directory is Homeboy-owned. It is
    /// inventoried at the registration path, offered to admission and cleanup
    /// as reclaimable, and removed like any managed store, while the recorded
    /// external target is never touched. That includes the reported incident
    /// shape: a build tree inside a registration whose recorded path is
    /// missing is still sized and reclaimed, not reported as a zero-byte
    /// orphan.
    #[test]
    fn explicit_registration_holding_build_output_is_reclaimed_without_touching_the_target() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let now = SystemTime::now();
        fs::write(external.path().join("artifact"), b"caller output").unwrap();
        let external_target = external.path().display().to_string();
        let registration = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            &external_target,
            now,
        )
        .unwrap();
        let registration_dir = shared_store_dir(
            root.path(),
            &format!("explicit-cargo-target:{external_target}"),
        );
        fs::create_dir_all(registration_dir.join("debug")).unwrap();
        fs::write(registration_dir.join("debug/x"), vec![b'x'; 9]).unwrap();
        drop(registration);
        let vanished = source.path().join("vanished-target");
        let strayed = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            "vanished-target",
            now,
        )
        .unwrap();
        let strayed_dir = shared_store_dir(
            root.path(),
            &format!("explicit-cargo-target:{}", vanished.display()),
        );
        fs::create_dir_all(strayed_dir.join("debug")).unwrap();
        fs::write(strayed_dir.join("debug/y"), vec![b'y'; 5]).unwrap();
        drop(strayed);
        for dir in [&registration_dir, &strayed_dir] {
            write_last_used(dir, now.checked_sub(Duration::from_secs(61)).unwrap()).unwrap();
        }
        assert!(registration_dir.is_dir());
        assert!(strayed_dir.is_dir());
        assert!(!vanished.exists(), "fixture requires a missing target");

        let stores = inventory(
            root.path(),
            now,
            Duration::from_secs(60),
            Duration::from_secs(3600),
        )
        .unwrap();
        assert_eq!(stores.len(), 2);
        let held = stores
            .iter()
            .find(|store| store.path == registration_dir.display().to_string())
            .unwrap();
        assert_eq!(held.size_bytes, 9);
        assert!(held.reasons.iter().any(|reason| reason == "age_expired"));
        let stray = stores
            .iter()
            .find(|store| store.path == strayed_dir.display().to_string())
            .unwrap();
        assert_eq!(stray.size_bytes, 5);
        assert!(stray.reasons.iter().any(|reason| reason == "age_expired"));
        assert!(!stores.iter().any(|store| store
            .reasons
            .iter()
            .any(|reason| reason.starts_with("skipped:"))));
        assert!(!stores.iter().any(|store| store
            .reasons
            .iter()
            .any(|reason| reason == "orphaned_explicit_registration")));

        let retention = crate::defaults::RetentionConfig {
            shared_store_reserve_bytes: 100,
            shared_store_reserve_inodes: 10,
            ..crate::defaults::RetentionConfig::default()
        };
        let error = admit_shared_cargo_target_with_capacity(
            root.path(),
            &retention,
            FilesystemCapacity {
                filesystem: "constrained-test-volume".to_string(),
                available_bytes: 99,
                available_inodes: 9,
            },
        )
        .unwrap_err();
        assert_eq!(error.details["eligible_reclaimable_bytes"], 14);
        assert_eq!(error.details["caller_owned_bytes"], 0);

        let dry_run = cleanup_shared_cargo_targets(options(root.path(), false, now)).unwrap();
        assert_eq!(dry_run.candidate_count, 2);
        assert_eq!(dry_run.inventory_bytes, 14);
        assert_eq!(dry_run.storage.managed_bytes, 14);
        assert_eq!(dry_run.storage.protected_bytes, 0);
        assert!(registration_dir.is_dir());
        assert!(strayed_dir.is_dir());
        assert!(external.path().join("artifact").is_file());

        let output = cleanup_shared_cargo_targets(options(root.path(), true, now)).unwrap();
        assert_eq!(output.applied_count, 2);
        assert!(!registration_dir.exists());
        assert!(!strayed_dir.exists());
        assert_eq!(
            fs::read(external.path().join("artifact")).unwrap(),
            b"caller output"
        );
        assert!(!vanished.exists());
    }

    /// Extra-Chill/homeboy#16187: a registration whose recorded external
    /// target is missing and whose lease is gone is an orphan: reported at the
    /// registration path with size 0 and reclaimed on apply.
    #[test]
    fn orphaned_explicit_registration_without_a_lease_is_reclaimed() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let now = SystemTime::now();
        let external_target = source.path().join("never-created-target");
        let registration = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            "never-created-target",
            now,
        )
        .unwrap();
        assert_eq!(registration.target_dir(), external_target.as_path());
        assert!(
            !external_target.exists(),
            "fixture requires a missing target"
        );
        let registration_dir = shared_store_dir(
            root.path(),
            &format!("explicit-cargo-target:{}", external_target.display()),
        );
        drop(registration);

        let stores = inventory(
            root.path(),
            now,
            Duration::from_secs(60),
            Duration::from_secs(3600),
        )
        .unwrap();
        assert_eq!(stores.len(), 1);
        assert_eq!(stores[0].path, registration_dir.display().to_string());
        assert_eq!(stores[0].size_bytes, 0);
        assert_eq!(
            stores[0].reasons,
            vec!["orphaned_explicit_registration".to_string()]
        );

        let dry_run = cleanup_shared_cargo_targets(options(root.path(), false, now)).unwrap();
        assert_eq!(dry_run.candidate_count, 1);
        assert!(registration_dir.is_dir());

        let output = cleanup_shared_cargo_targets(options(root.path(), true, now)).unwrap();
        assert_eq!(output.applied_count, 1);
        assert!(!registration_dir.exists());
    }

    /// Extra-Chill/homeboy#16187: an orphan whose lease is still live is not
    /// reclaimable yet: it keeps the caller-owned classification and survives
    /// an apply.
    #[test]
    fn orphaned_explicit_registration_with_an_active_lease_is_retained() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let now = SystemTime::now();
        let external_target = source.path().join("never-created-target");
        let registration = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            "never-created-target",
            now,
        )
        .unwrap();
        assert!(
            !external_target.exists(),
            "fixture requires a missing target"
        );
        let registration_dir = shared_store_dir(
            root.path(),
            &format!("explicit-cargo-target:{}", external_target.display()),
        );

        let output = cleanup_shared_cargo_targets(options(root.path(), true, now)).unwrap();
        assert_eq!(output.applied_count, 0);
        assert_eq!(output.retained_by_reason[CALLER_OWNED_EXPLICIT_TARGET], 1);
        assert!(registration_dir.is_dir());
        assert!(registration_dir.join(EXPLICIT_TARGET_FILE).is_file());
        assert!(!external_target.exists());
        drop(registration);
    }

    /// Extra-Chill/homeboy#16187: post-acquire eviction agrees with the
    /// inventory classification: build output inside an explicit registration
    /// is evictable when the store is idle, a lifecycle-only registration is
    /// not.
    #[test]
    fn eviction_reclaims_registration_output_but_not_pure_registrations() {
        let root = TempDir::new().unwrap();
        let source = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let now = SystemTime::now();
        fs::write(external.path().join("artifact"), b"caller output").unwrap();
        let external_target = external.path().display().to_string();
        let holding = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            &external_target,
            now,
        )
        .unwrap();
        let holding_dir = shared_store_dir(
            root.path(),
            &format!("explicit-cargo-target:{external_target}"),
        );
        fs::write(holding_dir.join("debug-artifact"), vec![b'x'; 4]).unwrap();
        drop(holding);
        let pure = acquire_explicit_cargo_target_in(
            root.path(),
            "caller-owned",
            source.path(),
            "generated-target",
            now,
        )
        .unwrap();
        let pure_dir = shared_store_dir(
            root.path(),
            &format!(
                "explicit-cargo-target:{}",
                source.path().join("generated-target").display()
            ),
        );
        drop(pure);
        for dir in [&holding_dir, &pure_dir] {
            write_last_used(dir, now.checked_sub(Duration::from_secs(61)).unwrap()).unwrap();
        }

        let removed =
            evict_stale_shared_cargo_targets(root.path(), &[], 0, now, Duration::from_secs(3600))
                .unwrap();

        assert_eq!(removed, vec![holding_dir.clone()]);
        assert!(pure_dir.is_dir());
        assert_eq!(
            fs::read(external.path().join("artifact")).unwrap(),
            b"caller output"
        );
    }
}
