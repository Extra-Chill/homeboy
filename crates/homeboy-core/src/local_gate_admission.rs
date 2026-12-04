//! Host-wide admission for local deterministic gates (#18555).
//!
//! Every Homeboy process on a host that shares one data root queues its local
//! gates through one registry. Ranking reuses the Lab step queue policy
//! ([`crate::lab_capacity::admission_order`]): priority lane, then the
//! least-occupied owner, then arrival, with the owner share cap while another
//! owner waits. Leases are OS file locks, so a killed process cannot strand a
//! slot or a queue entry.
//!
//! The Lab daemon on the same host reads [`counted_holders`] and charges those
//! gates against its step budget and its runner-child capacity, so Cooks run
//! with `--placement local` on a Lab host and remote work admitted by that
//! daemon draw from one slot pool instead of two. Gates of a Cook the daemon
//! already supervises (a step or runner child) are not charged twice.
use crate::lab_capacity::{
    admission_order, eta_upper_bound_seconds, owner_max_share_percent, owner_slot_cap, LabPriority,
    LabWaiter,
};
use crate::{Error, Result};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Positive slot limit for local gates on this host.
pub const LOCAL_GATE_SLOTS_ENV: &str = "HOMEBOY_LOCAL_GATE_SLOTS";
/// Positive one-minute load at which local gates stop being admitted while
/// another local gate already holds a slot.
pub const LOCAL_GATE_MAX_LOAD_ENV: &str = "HOMEBOY_LOCAL_GATE_MAX_LOAD";
const REGISTRY_DIR: &str = "local-gate-admission";
/// How often a queued local gate re-checks admission.
const ADMISSION_POLL: Duration = Duration::from_millis(250);

/// The one local admission predicate: the constraint that holds the next
/// gate, or `None` when a free slot would be admitted. Load at or above the
/// threshold holds the queue only while another local gate runs, so one gate
/// always makes forward progress. Pressure wins over slots because it keeps
/// holding after a slot frees.
fn admission_hold(
    load: Option<f64>,
    max_load: f64,
    active: usize,
    limit: usize,
) -> Option<&'static str> {
    if active > 0 && load.is_some_and(|load| load >= max_load) {
        Some("pressure")
    } else if active >= limit {
        Some("slots")
    } else {
        None
    }
}

/// Who is asking for a local gate slot.
#[derive(Debug, Clone)]
pub struct LocalGateClaim {
    /// Fairness unit: the workflow instance when the Cook runs inside one,
    /// otherwise the Cook.
    pub owner: String,
    pub cook_id: String,
    /// Public gate label (`gate-<index>`); private command text never lands here.
    pub gate: String,
    pub priority: LabPriority,
    /// Declared run time, used only for waiters' ETA estimates.
    pub budget: Option<Duration>,
    /// Daemon job (workflow step or runner child) supervising the Cook. That
    /// job already holds a daemon slot, so the daemon must not charge this
    /// gate a second time.
    pub daemon_job: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    ticket: String,
    #[serde(default)]
    owner: String,
    cook_id: String,
    gate: String,
    #[serde(default)]
    priority: LabPriority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budget_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon_job: Option<String>,
    queued_at_ms: u64,
    started_at_ms: Option<u64>,
    /// Host slot held once admitted; it selects the gate's CPU share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<usize>,
}

impl Entry {
    fn owner(&self) -> &str {
        if self.owner.is_empty() {
            &self.cook_id
        } else {
            &self.owner
        }
    }

    fn remaining(&self, now: u64) -> Option<Duration> {
        let budget = Duration::from_secs(self.budget_seconds?);
        let elapsed = Duration::from_millis(now.saturating_sub(self.started_at_ms.unwrap_or(now)));
        Some(budget.saturating_sub(elapsed))
    }
}

fn io(error: std::io::Error) -> Error {
    Error::internal_io(error.to_string(), Some("local gate admission".into()))
}

/// The registry this process shares with the rest of the host. `None` under
/// test isolation, where a host-wide queue would couple unrelated tests.
fn host_root() -> Result<Option<PathBuf>> {
    if cfg!(test) || crate::paths::hermetic_runtime_root().is_some() {
        return Ok(None);
    }
    Ok(Some(crate::paths::homeboy_data()?.join(REGISTRY_DIR)))
}

pub struct Registry {
    root: PathBuf,
    limit: usize,
    max_load: f64,
}

impl Registry {
    /// The host registry with operator configuration, or `None` under test
    /// isolation.
    pub fn host() -> Result<Option<Self>> {
        let Some(root) = host_root()? else {
            return Ok(None);
        };
        Self::configured(root).map(Some)
    }

    fn configured(root: PathBuf) -> Result<Self> {
        let cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let limit = std::env::var(LOCAL_GATE_SLOTS_ENV)
            .ok()
            .map(|value| {
                value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|limit| *limit > 0)
                    .ok_or_else(|| {
                        Error::invalid_argument(LOCAL_GATE_SLOTS_ENV, "expected a positive integer")
                    })
            })
            .transpose()?
            .unwrap_or((cpus / 2).max(1));
        let max_load = std::env::var(LOCAL_GATE_MAX_LOAD_ENV)
            .ok()
            .map(|value| {
                value
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|load| load.is_finite() && *load > 0.0)
                    .ok_or_else(|| {
                        Error::invalid_argument(
                            LOCAL_GATE_MAX_LOAD_ENV,
                            "expected a positive finite load",
                        )
                    })
            })
            .transpose()?
            .unwrap_or(cpus as f64);
        Ok(Self {
            root,
            limit,
            max_load,
        })
    }

    fn transaction<T>(
        &self,
        own: Option<&str>,
        update: impl FnOnce(&mut Vec<Entry>) -> T,
    ) -> Result<T> {
        fs::create_dir_all(&self.root).map_err(io)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join("registry.lock"))
            .map_err(io)?;
        lock.lock_exclusive().map_err(io)?;
        let state = self.root.join("queue.json");
        let mut entries: Vec<Entry> = match fs::read(&state) {
            // A torn or foreign file must not wedge every local gate.
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(error) => return Err(io(error)),
        };
        entries.retain(|entry| {
            if own == Some(entry.ticket.as_str()) {
                return true;
            }
            let path = self.root.join(format!("{}.lease", entry.ticket));
            match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(lease) => match lease.try_lock_exclusive() {
                    Ok(true) => {
                        let _ = fs::remove_file(path);
                        false
                    }
                    Ok(false) => true,
                    Err(_) => true, // Never oversubscribe on an uncertain lease.
                },
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            }
        });
        let result = update(&mut entries);
        let bytes = serde_json::to_vec(&entries)
            .map_err(|error| Error::internal_unexpected(error.to_string()))?;
        let tmp = self.root.join("queue.tmp");
        fs::write(&tmp, bytes).map_err(io)?;
        fs::rename(tmp, state).map_err(io)?;
        Ok(result)
    }

    fn pressure(&self, load: Option<f64>) -> serde_json::Value {
        serde_json::json!({
            "load_average_1m": load,
            "max_load": self.max_load,
            "blocked": load.is_some_and(|load| load >= self.max_load),
        })
    }

    /// Why the next gate would wait: the winning constraint, its measured
    /// value against the threshold, what clears it, and when it is re-checked.
    fn hold(&self, load: Option<f64>, remaining: &[Option<Duration>]) -> serde_json::Value {
        let active = remaining.len();
        let Some(constraint) = admission_hold(load, self.max_load, active, self.limit) else {
            return serde_json::Value::Null;
        };
        let (measured, threshold, detail, clear_condition, eta) = match constraint {
            "pressure" => {
                let load = load.unwrap_or_default();
                (
                        serde_json::json!(load),
                        serde_json::json!(self.max_load),
                        format!("load {load:.2} >= {:.2}", self.max_load),
                        format!(
                            "1-minute load average drops below {:.2}, or all {active} running local gates finish",
                            self.max_load
                        ),
                        // Every holder released admits the next gate under any load.
                        eta_upper_bound_seconds(remaining, 1, 1),
                    )
            }
            _ => (
                serde_json::json!(active),
                serde_json::json!(self.limit),
                format!("{active} of {} slots held", self.limit),
                "a running local gate finishes".to_string(),
                eta_upper_bound_seconds(remaining, 1, self.limit),
            ),
        };
        serde_json::json!({
            "constraint": constraint,
            "measured": measured,
            "threshold": threshold,
            "detail": detail,
            "clear_condition": clear_condition,
            "eta_seconds": eta,
            "eta_kind": "upper_bound_from_declared_budgets",
            "recheck_seconds": ADMISSION_POLL.as_secs_f64(),
        })
    }

    /// Join the queue. The returned permit holds its place until admitted or
    /// dropped.
    pub fn enqueue(self, claim: LocalGateClaim) -> Result<LocalGatePermit> {
        fs::create_dir_all(&self.root).map_err(io)?;
        let ticket = uuid::Uuid::new_v4().to_string();
        let lease = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(self.root.join(format!("{ticket}.lease")))
            .map_err(io)?;
        lease.lock_exclusive().map_err(io)?;
        self.transaction(Some(&ticket), |entries| {
            entries.push(Entry {
                ticket: ticket.clone(),
                owner: claim.owner,
                cook_id: claim.cook_id,
                gate: claim.gate,
                priority: claim.priority,
                budget_seconds: claim.budget.map(|budget| budget.as_secs().max(1)),
                daemon_job: claim.daemon_job,
                queued_at_ms: homeboy_engine_primitives::clock::now_ms(),
                started_at_ms: None,
                slot: None,
            })
        })?;
        Ok(LocalGatePermit {
            registry: self,
            ticket,
            slot: std::sync::OnceLock::new(),
            _lease: lease,
        })
    }
}

/// Waiter tickets ranked head first, by the Lab step queue policy.
fn ranked_waiters(entries: &[Entry], limit: usize) -> (Vec<usize>, usize) {
    let mut held = BTreeMap::new();
    for entry in entries.iter().filter(|entry| entry.started_at_ms.is_some()) {
        *held.entry(entry.owner().to_string()).or_insert(0usize) += 1;
    }
    let waiters = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.started_at_ms.is_none())
        .map(|(index, entry)| LabWaiter {
            ticket: index,
            owner: entry.owner().to_string(),
            priority: entry.priority,
            // Entries are already in enqueue order; the index breaks ties.
            arrived_ms: 0,
        })
        .collect::<Vec<_>>();
    let cap = owner_slot_cap(limit, owner_max_share_percent());
    (admission_order(&waiters, &held, cap), cap)
}

/// A place in the host-wide local gate queue; once admitted, a held slot.
pub struct LocalGatePermit {
    registry: Registry,
    ticket: String,
    slot: std::sync::OnceLock<usize>,
    _lease: File,
}

impl LocalGatePermit {
    /// Admit when this waiter heads the ranked queue and
    /// [`admission_hold`] names no constraint.
    fn try_admit(&self, load: Option<f64>) -> Result<std::result::Result<(), &'static str>> {
        let max_load = self.registry.max_load;
        let limit = self.registry.limit;
        self.registry
            .transaction(Some(&self.ticket), |entries| {
                let active = entries
                    .iter()
                    .filter(|entry| entry.started_at_ms.is_some())
                    .count();
                let own = entries.iter().position(|entry| entry.ticket == self.ticket);
                let (order, _) = ranked_waiters(entries, limit);
                let held = admission_hold(load, max_load, active, limit);
                match own {
                    Some(index) if held.is_none() && order.first() == Some(&index) => {
                        let slot = (0..limit)
                            .find(|slot| {
                                !entries.iter().any(|entry| {
                                    entry.started_at_ms.is_some() && entry.slot == Some(*slot)
                                })
                            })
                            .unwrap_or(active);
                        entries[index].started_at_ms =
                            Some(homeboy_engine_primitives::clock::now_ms());
                        entries[index].slot = Some(slot);
                        Ok(slot)
                    }
                    _ => Err(held.unwrap_or("queue_order")),
                }
            })
            .map(|decision| {
                decision.map(|slot| {
                    let _ = self.slot.set(slot);
                })
            })
    }

    /// The admitted host slot, once [`Self::try_admit`] succeeded.
    pub fn slot(&self) -> Option<usize> {
        self.slot.get().copied()
    }

    /// The CPUs this admitted gate is pinned to: its slot's disjoint share of
    /// the CPUs this process may use, so `nproc` inside the gate reports the
    /// share and aggregate gate parallelism stays within the slot budget.
    /// `None` before admission or when the share would cover every CPU.
    pub fn cpus(&self) -> Option<Vec<usize>> {
        crate::lab_capacity::local_gate_cpu_slice(
            &crate::lab_capacity::allowed_cpus(),
            self.registry.limit,
            self.slot()?,
        )
    }

    /// Wait for admission, polling `cancelled`. Returns the time spent queued,
    /// or `None` when cancelled first (the queue entry is released on drop).
    pub fn wait(
        &self,
        cancelled: impl Fn() -> bool,
        mut on_wait: impl FnMut(&str, Duration) -> Result<()>,
    ) -> Result<Option<Duration>> {
        let started = Instant::now();
        loop {
            if cancelled() {
                return Ok(None);
            }
            match self.try_admit(
                homeboy_engine_primitives::host_telemetry::load_average().map(|load| load.one),
            )? {
                Ok(()) => return Ok(Some(started.elapsed())),
                Err(reason) => on_wait(reason, ADMISSION_POLL)?,
            }
            std::thread::sleep(ADMISSION_POLL);
        }
    }
}

impl Drop for LocalGatePermit {
    fn drop(&mut self) {
        let _ = self.registry.transaction(Some(&self.ticket), |entries| {
            entries.retain(|entry| entry.ticket != self.ticket)
        });
        let _ = fs::remove_file(self.registry.root.join(format!("{}.lease", self.ticket)));
    }
}

/// Live host view shared by `agent-task capacity` and `agent-task status`;
/// needs no daemon transport. Field names follow the Lab step queue snapshot.
pub fn snapshot() -> Result<serde_json::Value> {
    match Registry::host()? {
        Some(registry) => snapshot_for(
            &registry,
            homeboy_engine_primitives::host_telemetry::load_average().map(|load| load.one),
        ),
        None => Ok(serde_json::json!({"available": false, "reason": "test isolation"})),
    }
}

fn snapshot_for(registry: &Registry, load: Option<f64>) -> Result<serde_json::Value> {
    let limit = registry.limit;
    let pressure = registry.pressure(load);
    let entries = &live_entries(&registry.root);
    let now = homeboy_engine_primitives::clock::now_ms();
    let (order, cap) = ranked_waiters(entries, limit);
    let holders = entries
        .iter()
        .filter(|entry| entry.started_at_ms.is_some())
        .collect::<Vec<_>>();
    let remaining = holders
        .iter()
        .map(|entry| entry.remaining(now))
        .collect::<Vec<_>>();
    let holder_values = holders
        .iter()
        .map(|entry| {
            serde_json::json!({
                "owner": entry.owner(), "cook_id": entry.cook_id, "gate": entry.gate,
                "priority": entry.priority, "slot": entry.slot,
                "elapsed_seconds": now.saturating_sub(entry.started_at_ms.unwrap_or(now)) / 1000,
                "budget_seconds": entry.budget_seconds,
                "daemon_slot": entry.daemon_job.is_some(),
            })
        })
        .collect::<Vec<_>>();
    let waiting = order
        .iter()
        .enumerate()
        .map(|(index, ticket)| {
            let entry = &entries[*ticket];
            serde_json::json!({
                "queue_position": index + 1, "owner": entry.owner(), "cook_id": entry.cook_id,
                "gate": entry.gate, "priority": entry.priority,
                "waited_seconds": now.saturating_sub(entry.queued_at_ms) / 1000,
                "eta_seconds": eta_upper_bound_seconds(&remaining, index + 1, limit),
            })
        })
        .collect::<Vec<_>>();
    let hold = registry.hold(load, &remaining);
    Ok(serde_json::json!({
        "available": true,
        "active_slots": holders.len(),
        // Effective: a slot that admission would hold is not free.
        "free_slots": if hold.is_null() { limit.saturating_sub(holders.len()) } else { 0 },
        "admissible": hold.is_null(),
        "hold": hold,
        "slot_limit": limit,
        "owner_max_share_percent": owner_max_share_percent(),
        "owner_slot_cap": cap,
        "lab_charged_holders": count_charged(entries),
        "holders": holder_values,
        "waiting": waiting,
        "eta_kind": "upper_bound_from_declared_budgets",
        "pressure": pressure,
    }))
}

fn count_charged(entries: &[Entry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.started_at_ms.is_some() && entry.daemon_job.is_none())
        .count()
}

/// Local gates holding a host slot that no daemon step slot already covers.
/// The Lab daemon charges these against its step and runner admission
/// budgets. Read-only and lock-free (the registry is replaced atomically), so
/// admission loops can poll it; entries whose lease is no longer held are not
/// counted. Best effort: an unreadable registry charges nothing rather than
/// wedging the daemon.
pub fn counted_holders() -> usize {
    let Ok(Some(root)) = host_root() else {
        return 0;
    };
    counted_holders_in(&root)
}

fn counted_holders_in(root: &std::path::Path) -> usize {
    count_charged(&live_entries(root))
}

/// The registry's live entries, read without its lock or any write: the queue
/// file is replaced atomically, and an entry whose lease this probe can take
/// belongs to a dead process. Read-only views (`status`, `capacity`, the Lab
/// daemon's charge) use this; only queue members prune through
/// [`Registry::transaction`].
fn live_entries(root: &std::path::Path) -> Vec<Entry> {
    let Ok(bytes) = fs::read(root.join("queue.json")) else {
        return Vec::new();
    };
    let mut entries: Vec<Entry> = serde_json::from_slice(&bytes).unwrap_or_default();
    entries.retain(
        |entry| match File::open(root.join(format!("{}.lease", entry.ticket))) {
            Ok(lease) => !matches!(FileExt::try_lock_shared(&lease), Ok(true)),
            Err(_) => false,
        },
    );
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(owner: &str, cook: &str, gate: &str) -> LocalGateClaim {
        LocalGateClaim {
            owner: owner.into(),
            cook_id: cook.into(),
            gate: gate.into(),
            priority: LabPriority::Normal,
            budget: None,
            daemon_job: None,
        }
    }

    fn registry(root: &std::path::Path, limit: usize) -> Registry {
        Registry {
            root: root.into(),
            limit,
            max_load: 4.0,
        }
    }

    #[test]
    fn local_capacity_admission_queues_and_releases_fifo() {
        let root = tempfile::tempdir().unwrap();
        let first = registry(root.path(), 1)
            .enqueue(claim("cook-a", "cook-a", "gate-1"))
            .unwrap();
        assert!(first.try_admit(None).unwrap().is_ok());
        assert_eq!(first.slot(), Some(0));
        let second = registry(root.path(), 1)
            .enqueue(claim("cook-b", "cook-b", "gate-2"))
            .unwrap();
        assert!(second.try_admit(None).unwrap().is_err());
        assert_eq!(second.slot(), None);
        let snapshot = snapshot_for(&registry(root.path(), 1), None).unwrap();
        assert_eq!(snapshot["active_slots"], 1);
        assert_eq!(snapshot["free_slots"], 0);
        assert_eq!(snapshot["waiting"][0]["cook_id"], "cook-b");
        assert_eq!(snapshot["waiting"][0]["queue_position"], 1);
        assert_eq!(snapshot["holders"][0]["cook_id"], "cook-a");
        drop(first);
        assert!(second.try_admit(None).unwrap().is_ok());
        assert_eq!(
            snapshot_for(&registry(root.path(), 1), None).unwrap()["holders"][0]["cook_id"],
            "cook-b"
        );
    }

    #[test]
    fn local_capacity_admission_pressure_holds_only_behind_a_running_gate() {
        let root = tempfile::tempdir().unwrap();
        let first = registry(root.path(), 2)
            .enqueue(claim("a", "a", "gate-1"))
            .unwrap();
        assert!(
            first.try_admit(Some(100.0)).unwrap().is_ok(),
            "an idle host always admits one gate"
        );
        let second = registry(root.path(), 2)
            .enqueue(claim("b", "b", "gate-1"))
            .unwrap();
        assert!(
            second.try_admit(Some(100.0)).unwrap().is_err(),
            "pressure holds a free slot"
        );
        assert!(second.try_admit(Some(1.0)).unwrap().is_ok());
    }

    /// #19790: a pressure hold publishes zero effective free slots and names
    /// the winning constraint, its value against the threshold, and what
    /// clears it, instead of advertising free slots it will not admit.
    #[test]
    fn local_capacity_pressure_hold_publishes_no_free_slots_and_its_reason() {
        let root = tempfile::tempdir().unwrap();
        let mut busy = claim("a", "a", "gate-1");
        busy.budget = Some(Duration::from_secs(120));
        let first = registry(root.path(), 4).enqueue(busy).unwrap();
        assert!(first.try_admit(None).unwrap().is_ok());

        let snapshot = snapshot_for(&registry(root.path(), 4), Some(26.77)).unwrap();
        assert_eq!(snapshot["active_slots"], 1);
        assert_eq!(snapshot["admissible"], false);
        assert_eq!(snapshot["free_slots"], 0, "{snapshot}");
        let hold = &snapshot["hold"];
        assert_eq!(hold["constraint"], "pressure");
        assert_eq!(hold["measured"], 26.77);
        assert_eq!(hold["threshold"], 4.0);
        assert_eq!(hold["detail"], "load 26.77 >= 4.00");
        assert!(hold["clear_condition"]
            .as_str()
            .unwrap()
            .contains("drops below 4.00"));
        assert_eq!(hold["eta_seconds"], 120);
        assert_eq!(hold["recheck_seconds"], 0.25);

        let calm = snapshot_for(&registry(root.path(), 4), Some(1.0)).unwrap();
        assert_eq!(calm["admissible"], true);
        assert_eq!(calm["free_slots"], 3);
        assert!(calm["hold"].is_null());

        let full = snapshot_for(&registry(root.path(), 1), None).unwrap();
        assert_eq!(full["hold"]["constraint"], "slots");
        assert_eq!(full["hold"]["detail"], "1 of 1 slots held");
    }

    #[test]
    fn local_capacity_admission_caps_one_owner_while_another_waits() {
        let root = tempfile::tempdir().unwrap();
        let held = registry(root.path(), 2)
            .enqueue(claim("workflow", "cook-1", "gate-1"))
            .unwrap();
        assert!(held.try_admit(None).unwrap().is_ok());
        let same_owner = registry(root.path(), 2)
            .enqueue(claim("workflow", "cook-2", "gate-1"))
            .unwrap();
        let other = registry(root.path(), 2)
            .enqueue(claim("remote", "cook-3", "gate-1"))
            .unwrap();
        assert!(
            same_owner.try_admit(None).unwrap().is_err(),
            "an owner at its share cap yields to another waiting owner"
        );
        assert!(other.try_admit(None).unwrap().is_ok());
    }

    #[test]
    fn local_capacity_admission_assigns_disjoint_reusable_slots() {
        let root = tempfile::tempdir().unwrap();
        let first = registry(root.path(), 2)
            .enqueue(claim("a", "a", "gate-1"))
            .unwrap();
        assert!(first.try_admit(None).unwrap().is_ok());
        let second = registry(root.path(), 2)
            .enqueue(claim("b", "b", "gate-1"))
            .unwrap();
        assert!(second.try_admit(None).unwrap().is_ok());
        assert_eq!((first.slot(), second.slot()), (Some(0), Some(1)));
        drop(first);
        let third = registry(root.path(), 2)
            .enqueue(claim("c", "c", "gate-1"))
            .unwrap();
        assert!(third.try_admit(None).unwrap().is_ok());
        assert_eq!(third.slot(), Some(0), "a released slot is reused");
    }

    #[test]
    fn local_capacity_admission_reaps_abandoned_leases() {
        let root = tempfile::tempdir().unwrap();
        let first = registry(root.path(), 1)
            .enqueue(claim("dead", "dead", "gate-1"))
            .unwrap();
        assert!(first.try_admit(None).unwrap().is_ok());
        // Simulate process exit without the permit's drop.
        FileExt::unlock(&first._lease).unwrap();
        let next = registry(root.path(), 1)
            .enqueue(claim("live", "live", "gate-2"))
            .unwrap();
        assert!(next.try_admit(None).unwrap().is_ok());
    }

    #[test]
    fn lab_charges_only_gates_without_a_step_slot() {
        let root = tempfile::tempdir().unwrap();
        let bare = registry(root.path(), 4)
            .enqueue(claim("bare", "bare", "gate-1"))
            .unwrap();
        assert!(bare.try_admit(None).unwrap().is_ok());
        let mut stepped = claim("wf", "stepped", "gate-1");
        stepped.daemon_job = Some("job-1".into());
        let stepped = registry(root.path(), 4).enqueue(stepped).unwrap();
        assert!(stepped.try_admit(None).unwrap().is_ok());
        let snapshot = snapshot_for(&registry(root.path(), 4), None).unwrap();
        assert_eq!(snapshot["active_slots"], 2);
        assert_eq!(snapshot["lab_charged_holders"], 1);
        assert_eq!(counted_holders_in(root.path()), 1);
        drop(bare);
        assert_eq!(counted_holders_in(root.path()), 0);
    }
}
