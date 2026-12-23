//! Host-wide admission for local Cook providers and deterministic gates.
//!
//! Every Homeboy process on a host that shares one data root queues its local
//! work through one registry. Ranking reuses the Lab step queue policy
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
//!
//! Each gate reserves its [`GateWeight`] (#20171): running gates' reserved
//! CPUs plus the candidate's must fit the host's CPUs, and light gates ride a
//! lane that bypasses load and CPU weight holds but shares the global cap.
use crate::lab_capacity::gate_weight::{light_lane_slots, GateWeight, GateWeightSource};
use crate::lab_capacity::{
    admission_order, eta_upper_bound_seconds, owner_max_share_percent, owner_slot_cap, LabPriority,
    LabWaiter,
};
use crate::{Error, Result};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Positive slot limit for local Cook providers and gates on this host.
pub const LOCAL_GATE_SLOTS_ENV: &str = "HOMEBOY_LOCAL_GATE_SLOTS";
/// Positive one-minute load at which heavy local gates stop being admitted
/// while another heavy local gate already holds a slot.
pub const LOCAL_GATE_MAX_LOAD_ENV: &str = "HOMEBOY_LOCAL_GATE_MAX_LOAD";
const REGISTRY_DIR: &str = "local-gate-admission";
/// How often a queued request re-checks admission.
const ADMISSION_POLL: Duration = Duration::from_millis(250);

fn sample_load() -> Option<f64> {
    crate::host_load::host_load_averages().map(|load| load[0])
}

/// What admitted local gates hold, by lane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Held {
    /// Admitted heavy gates, each holding a host slot.
    heavy: usize,
    /// CPU weight the admitted heavy gates reserve.
    reserved: usize,
    /// Admitted light-lane gates.
    light: usize,
}

impl Held {
    fn of(entries: &[Entry]) -> Self {
        let mut held = Self::default();
        for entry in entries.iter().filter(|entry| entry.started_at_ms.is_some()) {
            if entry.light {
                held.light += 1;
            } else {
                held.heavy += 1;
                held.reserved += entry.cpu_weight;
            }
        }
        held
    }
}

/// The candidate gate admission judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    cpu_weight: usize,
    light: bool,
}

/// The one local admission predicate: the constraint that holds `candidate`,
/// or `None` when it would be admitted. All work shares the slot limit.
/// Light gates also have their own lane cap; heavy work is held by load at
/// or above the threshold and by CPU weight that would exceed the host's CPUs,
/// but load and weight only while another heavy gate runs, so one gate
/// always makes forward progress. Pressure wins because it keeps holding
/// after a slot frees.
fn admission_hold(
    registry: &Registry,
    load: Option<f64>,
    held: Held,
    candidate: Candidate,
) -> Option<&'static str> {
    if !candidate.light && held.heavy > 0 && load.is_some_and(|load| load >= registry.max_load) {
        Some("pressure")
    } else if held.heavy + held.light >= registry.limit {
        Some("slots")
    } else if candidate.light {
        (held.light >= registry.light_slots).then_some("light_lane")
    } else if held.heavy > 0 && held.reserved + candidate.cpu_weight > registry.cpus {
        Some("cpu_weight")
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
    pub run_id: Option<String>,
    /// Public work label (`gate-<index>` or `provider`); never command text.
    pub gate: String,
    pub priority: LabPriority,
    /// Declared run time, used only for waiters' ETA estimates.
    pub budget: Option<Duration>,
    /// Daemon job (workflow step or runner child) supervising the Cook. That
    /// job already holds a daemon slot, so the daemon must not charge this
    /// gate a second time.
    pub daemon_job: Option<String>,
    /// CPUs the gate reserves and where that came from.
    pub weight: GateWeight,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    ticket: String,
    #[serde(default)]
    owner: String,
    cook_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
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
    /// Light-lane gates hold none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<usize>,
    #[serde(default)]
    cpu_weight: usize,
    #[serde(default)]
    weight_source: GateWeightSource,
    #[serde(default)]
    light: bool,
}

impl Entry {
    fn owner(&self) -> &str {
        if self.owner.is_empty() {
            &self.cook_id
        } else {
            &self.owner
        }
    }

    fn candidate(&self) -> Candidate {
        Candidate {
            cpu_weight: self.cpu_weight,
            light: self.light,
        }
    }

    fn with_weight(&self, mut value: serde_json::Value) -> serde_json::Value {
        value["cpu_weight"] = serde_json::json!(self.cpu_weight);
        value["weight_source"] = serde_json::json!(self.weight_source);
        value["light"] = serde_json::json!(self.light);
        value
    }

    fn remaining(&self, now: u64) -> Option<Duration> {
        let budget = Duration::from_secs(self.budget_seconds?);
        let elapsed = Duration::from_millis(now.saturating_sub(self.started_at_ms.unwrap_or(now)));
        // A live holder that has already overrun its budget has no usable ETA.
        budget.checked_sub(elapsed).filter(|left| !left.is_zero())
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
    /// CPU weight heavy gates may reserve together.
    cpus: usize,
    /// Light-lane gates admitted at once.
    light_slots: usize,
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

    /// Use the same queue against an explicitly bound Cook data root.
    pub fn in_data_root(data_root: &std::path::Path) -> Result<Self> {
        Self::configured(data_root.join(REGISTRY_DIR))
    }

    /// Read capacity and queue standing without acquiring or modifying a lease.
    pub fn snapshot(&self) -> serde_json::Value {
        snapshot_for(self, sample_load())
    }

    fn configured(root: PathBuf) -> Result<Self> {
        let cpus = crate::host_load::host_cpu_count();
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
            .unwrap_or((cpus / 4).clamp(1, 4));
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
            cpus,
            light_slots: light_lane_slots(),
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
            // Do not treat unreadable state as spare capacity.
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                Error::internal_unexpected(format!("invalid local admission queue: {error}"))
            })?,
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

    /// Why local work would wait, using the budgets of the holders that
    /// consume the binding resource.
    fn hold(
        &self,
        load: Option<f64>,
        held: Held,
        next: Candidate,
        remaining: &[Option<Duration>],
    ) -> serde_json::Value {
        let active = held.heavy;
        let Some(constraint) = admission_hold(self, load, held, next) else {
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
            "light_lane" => (
                serde_json::json!(held.light),
                serde_json::json!(self.light_slots),
                format!("{} of {} light slots held", held.light, self.light_slots),
                "a running light gate finishes".to_string(),
                eta_upper_bound_seconds(remaining, 1, self.light_slots),
            ),
            "cpu_weight" => (
                serde_json::json!(held.reserved + next.cpu_weight),
                serde_json::json!(self.cpus),
                format!(
                    "{} CPUs reserved + {} requested > {} CPUs",
                    held.reserved, next.cpu_weight, self.cpus
                ),
                "running local gates finish and release their CPU weight".to_string(),
                eta_upper_bound_seconds(remaining, 1, 1),
            ),
            _ => (
                serde_json::json!(active + held.light),
                serde_json::json!(self.limit),
                format!("{} of {} slots held", active + held.light, self.limit),
                "a running local provider or gate finishes".to_string(),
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
                run_id: claim.run_id,
                gate: claim.gate,
                priority: claim.priority,
                budget_seconds: claim.budget.map(|budget| budget.as_secs().max(1)),
                daemon_job: claim.daemon_job,
                queued_at_ms: homeboy_engine_primitives::clock::now_ms(),
                started_at_ms: None,
                slot: None,
                cpu_weight: claim.weight.cpus,
                weight_source: claim.weight.source,
                light: claim.weight.light(),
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

/// Waiter tickets in one lane (`light` or heavy) ranked head first, by the
/// Lab step queue policy. Each lane queues on its own, so a held light gate
/// never stalls heavy waiters and heavy waiters never stall light gates.
fn ranked_waiters(entries: &[Entry], limit: usize, light: bool) -> (Vec<usize>, usize) {
    let mut held = BTreeMap::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.started_at_ms.is_some() && entry.light == light)
    {
        *held.entry(entry.owner().to_string()).or_insert(0usize) += 1;
    }
    let waiters = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.started_at_ms.is_none() && entry.light == light)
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

/// Live controller conditions for a queued gate before it is admitted.
#[derive(Clone, Copy)]
pub struct LocalGateQueueObservation {
    pub load: Option<f64>,
    pub max_load: f64,
    pub eta_seconds: Option<u64>,
}

impl LocalGatePermit {
    fn queue_observation(&self, load: Option<f64>) -> LocalGateQueueObservation {
        let entries = live_entries(&self.registry.root);
        let queue = QueueView::new(&self.registry, &entries, load);
        let eta_seconds = self.standing(&queue)["eta_seconds"].as_u64();
        LocalGateQueueObservation {
            load,
            max_load: self.registry.max_load,
            eta_seconds,
        }
    }

    /// The same live wait evidence as capacity, selected by this permit's ticket.
    pub fn waiting(&self) -> serde_json::Value {
        let load = sample_load();
        let entries = live_entries(&self.registry.root);
        let queue = QueueView::new(&self.registry, &entries, load);
        let mut wait = self.standing(&queue);
        if wait.is_object() {
            attach_wait_evidence(
                &mut wait,
                &serde_json::json!(queue.holders()),
                self.registry.pressure(load),
            );
        }
        wait
    }

    fn standing(&self, queue: &QueueView<'_>) -> serde_json::Value {
        let entries = queue.entries;
        let Some(index) = entries.iter().position(|entry| entry.ticket == self.ticket) else {
            return serde_json::Value::Null;
        };
        let order = if entries[index].light {
            &queue.light_order
        } else {
            &queue.order
        };
        order
            .iter()
            .position(|&waiter| waiter == index)
            .map(|position| queue.waiter(order, position))
            .unwrap_or_default()
    }

    /// Admit when this waiter heads its lane's ranked queue and
    /// [`admission_hold`] names no constraint.
    fn try_admit(&self, load: Option<f64>) -> Result<std::result::Result<(), &'static str>> {
        let registry = &self.registry;
        let limit = registry.limit;
        registry
            .transaction(Some(&self.ticket), |entries| {
                let held = Held::of(entries);
                let Some(index) = entries.iter().position(|entry| entry.ticket == self.ticket)
                else {
                    return Err("queue_order");
                };
                let candidate = entries[index].candidate();
                let lane_slots = if candidate.light {
                    registry.light_slots
                } else {
                    limit
                };
                let (order, _) = ranked_waiters(entries, lane_slots, candidate.light);
                let hold = admission_hold(registry, load, held, candidate);
                if hold.is_some() || order.first() != Some(&index) {
                    return Err(hold.unwrap_or("queue_order"));
                }
                // Heavy gates pin to a disjoint slot share; light gates do not.
                let slot = (!candidate.light).then(|| {
                    (0..limit)
                        .find(|slot| {
                            !entries.iter().any(|entry| {
                                entry.started_at_ms.is_some() && entry.slot == Some(*slot)
                            })
                        })
                        .unwrap_or(held.heavy)
                });
                entries[index].started_at_ms = Some(homeboy_engine_primitives::clock::now_ms());
                entries[index].slot = slot;
                Ok(slot)
            })
            .map(|decision| {
                decision.map(|slot| {
                    if let Some(slot) = slot {
                        let _ = self.slot.set(slot);
                    }
                })
            })
    }

    /// The admitted host slot, once [`Self::try_admit`] admitted a heavy gate.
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

    /// Wait for admission. A caller may withdraw the still-queued gate before
    /// the first admission check or any subsequent poll. The caller owns the
    /// permit and drops it before dispatching elsewhere.
    pub fn wait_with_recheck<T>(
        &self,
        cancelled: impl Fn() -> bool,
        mut on_wait: impl FnMut(&str, Duration) -> Result<()>,
        mut before_admission: Option<impl FnMut(LocalGateQueueObservation) -> Option<T>>,
    ) -> Result<ControlFlow<T, Option<Duration>>> {
        let started = Instant::now();
        loop {
            if cancelled() {
                return Ok(ControlFlow::Continue(None));
            }
            let load = sample_load();
            if let Some(recheck) = &mut before_admission {
                let redirect = recheck(self.queue_observation(load));
                // Remote observations may take time; cancellation still wins.
                if cancelled() {
                    return Ok(ControlFlow::Continue(None));
                }
                if let Some(redirect) = redirect {
                    return Ok(ControlFlow::Break(redirect));
                }
            }
            match self.try_admit(load)? {
                Ok(()) => return Ok(ControlFlow::Continue(Some(started.elapsed()))),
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
        Some(registry) => Ok(registry.snapshot()),
        None => Ok(serde_json::json!({"available": false, "reason": "test isolation"})),
    }
}

/// Queue standing and the pressure hold for one Cook in a capacity snapshot.
pub fn waiting_cook(snapshot: &serde_json::Value, ids: &[&str]) -> Option<serde_json::Value> {
    let waiting = snapshot["waiting"].as_array()?;
    let mut wait = ids
        .iter()
        .find_map(|id| {
            waiting
                .iter()
                .find(|entry| entry["run_id"].as_str() == Some(*id))
        })
        .or_else(|| {
            waiting.iter().find(|entry| {
                entry["cook_id"]
                    .as_str()
                    .is_some_and(|id| ids.contains(&id))
            })
        })?
        .clone();
    attach_wait_evidence(
        &mut wait,
        &snapshot["holders"],
        snapshot["pressure"].clone(),
    );
    Some(wait)
}

fn attach_wait_evidence(
    wait: &mut serde_json::Value,
    holders: &serde_json::Value,
    pressure: serde_json::Value,
) {
    if let Some(hold) = wait
        .as_object_mut()
        .and_then(|map| map.remove("hold_detail"))
    {
        wait["hold"] = hold;
    }
    let light = wait["light"].as_bool();
    let all_lanes = matches!(
        wait["hold"]["constraint"].as_str(),
        Some("slots" | "queue_order")
    );
    wait["holders"] = serde_json::json!(holders
        .as_array()
        .into_iter()
        .flatten()
        .filter(|holder| all_lanes || holder["light"].as_bool() == light)
        .collect::<Vec<_>>());
    wait["pressure"] = pressure;
}

fn snapshot_for(registry: &Registry, load: Option<f64>) -> serde_json::Value {
    let limit = registry.limit;
    let entries = live_entries(&registry.root);
    let queue = QueueView::new(registry, &entries, load);
    let held = queue.held;
    let waiting = [&queue.order, &queue.light_order]
        .into_iter()
        .flat_map(|order| queue.lane_waiters(order))
        .collect::<Vec<_>>();
    let next = queue
        .order
        .first()
        .map(|&index| entries[index].candidate())
        .unwrap_or(Candidate {
            cpu_weight: 1,
            light: false,
        });
    let hold = queue.hold(next);
    let active = held.heavy + held.light;
    serde_json::json!({
        "available": true,
        "active_slots": active,
        // Effective: a slot that admission would hold is not free.
        "free_slots": if hold.is_null() { limit.saturating_sub(active) } else { 0 },
        "admissible": hold.is_null(),
        "hold": hold,
        "slot_limit": limit,
        "cpus": registry.cpus,
        "reserved_cpu_weight": held.reserved,
        "light_lane": {"active": held.light, "slots": registry.light_slots},
        "owner_max_share_percent": owner_max_share_percent(),
        "owner_slot_cap": queue.cap,
        "lab_charged_holders": count_charged(&entries),
        "holders": queue.holders(),
        "waiting": waiting,
        "eta_kind": "upper_bound_from_declared_budgets",
        "pressure": registry.pressure(load),
    })
}

struct QueueView<'a> {
    registry: &'a Registry,
    entries: &'a [Entry],
    load: Option<f64>,
    now: u64,
    held: Held,
    order: Vec<usize>,
    light_order: Vec<usize>,
    cap: usize,
}

impl<'a> QueueView<'a> {
    fn new(registry: &'a Registry, entries: &'a [Entry], load: Option<f64>) -> Self {
        let (order, cap) = ranked_waiters(entries, registry.limit, false);
        let (light_order, _) = ranked_waiters(entries, registry.light_slots, true);
        Self {
            registry,
            entries,
            load,
            order,
            light_order,
            cap,
            now: homeboy_engine_primitives::clock::now_ms(),
            held: Held::of(entries),
        }
    }

    fn running(&self) -> impl Iterator<Item = &Entry> {
        self.entries
            .iter()
            .filter(|entry| entry.started_at_ms.is_some())
    }

    fn remaining(&self, light: Option<bool>) -> Vec<Option<Duration>> {
        self.running()
            .filter(|entry| light.is_none_or(|light| entry.light == light))
            .map(|entry| entry.remaining(self.now))
            .collect()
    }

    fn hold(&self, candidate: Candidate) -> serde_json::Value {
        let constraint = admission_hold(self.registry, self.load, self.held, candidate);
        let lane = match constraint {
            Some("slots") => None,
            _ => Some(candidate.light),
        };
        self.registry
            .hold(self.load, self.held, candidate, &self.remaining(lane))
    }

    fn holders(&self) -> Vec<serde_json::Value> {
        self.running().map(|entry| entry.with_weight(serde_json::json!({
            "owner": entry.owner(), "cook_id": entry.cook_id, "run_id": entry.run_id,
            "gate": entry.gate, "priority": entry.priority, "slot": entry.slot,
            "elapsed_seconds": self.now.saturating_sub(entry.started_at_ms.unwrap_or(self.now)) / 1000,
            "budget_seconds": entry.budget_seconds,
            "daemon_slot": entry.daemon_job.is_some(),
        }))).collect()
    }

    fn lane_waiters(&self, order: &[usize]) -> Vec<serde_json::Value> {
        (0..order.len())
            .map(|position| self.waiter(order, position))
            .collect()
    }

    fn waiter(&self, order: &[usize], position: usize) -> serde_json::Value {
        let entry = &self.entries[order[position]];
        let mut hold = self.hold(entry.candidate());
        let eta = if position == 0 {
            if hold.is_null() {
                Some(0)
            } else {
                hold["eta_seconds"].as_u64()
            }
        } else {
            // A conservative bound for this ranking: wait for all current
            // holders, then for each waiter ahead to run alone. This also
            // works when high load or CPU weights prevent filling all slots.
            eta_upper_bound_seconds(&self.remaining(None), 1, 1).and_then(|running| {
                order[..position].iter().try_fold(running, |total, &index| {
                    total.checked_add(self.entries[index].budget_seconds?)
                })
            })
        };
        if hold.is_null() {
            hold = serde_json::json!({
                "constraint": "queue_order",
                "detail": if position == 0 { "at the head of the local queue" } else { "earlier-ranked local work has precedence" },
                "clear_condition": if position == 0 { "this request next checks admission" } else { "earlier-ranked work is admitted and capacity is available" },
                "recheck_seconds": ADMISSION_POLL.as_secs_f64(),
            });
        }
        entry.with_weight(serde_json::json!({
            "queue_position": position + 1, "owner": entry.owner(), "cook_id": entry.cook_id,
            "run_id": entry.run_id, "gate": entry.gate, "priority": entry.priority,
            "waited_seconds": self.now.saturating_sub(entry.queued_at_ms) / 1000,
            "eta_seconds": eta, "eta_kind": "upper_bound_from_declared_budgets",
            "hold": hold["constraint"], "hold_detail": hold,
        }))
    }
}

fn count_charged(entries: &[Entry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.started_at_ms.is_some() && entry.daemon_job.is_none())
        .count()
}

/// Local work holding a host slot that no daemon step slot already covers.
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
            run_id: None,
            gate: gate.into(),
            priority: LabPriority::Normal,
            budget: None,
            daemon_job: None,
            // Declared one CPU with no record: heavy lane, never weight-bound.
            weight: GateWeight::derive(&[], Some(1), 32),
        }
    }

    fn registry(root: &std::path::Path, limit: usize) -> Registry {
        Registry {
            root: root.into(),
            limit,
            max_load: 4.0,
            cpus: 32,
            light_slots: 2,
        }
    }

    fn sample(cpu_ms: u64, wall_ms: u64) -> crate::lab_capacity::gate_weight::GateDemandSample {
        crate::lab_capacity::gate_weight::GateDemandSample { cpu_ms, wall_ms }
    }

    fn weighted(owner: &str, weight: GateWeight) -> LocalGateClaim {
        LocalGateClaim {
            weight,
            ..claim(owner, owner, "gate-1")
        }
    }

    #[test]
    fn queued_gate_can_withdraw_before_local_admission() {
        let root = tempfile::tempdir().unwrap();
        let reg = || registry(root.path(), 1);
        let holder = reg()
            .enqueue(LocalGateClaim {
                budget: Some(Duration::from_secs(600)),
                ..claim("holder", "holder", "gate-1")
            })
            .unwrap();
        assert_eq!(holder.try_admit(Some(1.0)).unwrap(), Ok(()));
        let waiter = reg().enqueue(claim("waiter", "waiter", "gate-1")).unwrap();
        let mut saw_wait = false;
        let mut polls = 0;
        let decision = waiter
            .wait_with_recheck(
                || false,
                |_, _| {
                    saw_wait = true;
                    Ok(())
                },
                Some(|observation: LocalGateQueueObservation| {
                    assert!(observation.eta_seconds.is_some_and(|eta| eta > 300));
                    polls += 1;
                    (polls == 2).then_some("lab")
                }),
            )
            .unwrap();
        assert!(saw_wait);
        assert_eq!(decision, ControlFlow::Break("lab"));
        assert_eq!(waiter.slot(), None);
        drop(waiter);
        assert!(snapshot_for(&reg(), Some(1.0))["waiting"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    /// #20171: a gate measured at ~0.1 CPU is admitted beside running heavy
    /// gates on a hot host, past a queued heavy gate, up to the light lane's
    /// cap; a gate measured at ~8 CPUs still waits on CPU weight.
    #[test]
    fn local_dispatch_gate_weight_light_gate_admits_beside_heavy_gates_on_a_hot_host() {
        let root = tempfile::tempdir().unwrap();
        let reg = || registry(root.path(), 8);
        let heavy = || GateWeight::derive(&[sample(80_000, 10_000)], None, 32);
        let light = || GateWeight::derive(&[sample(100, 1_000)], None, 32);
        assert_eq!((heavy().cpus, heavy().light()), (8, false));
        assert!(light().light());

        let running = (0..4)
            .map(|index| {
                let permit = reg()
                    .enqueue(weighted(&format!("suite-{index}"), heavy()))
                    .unwrap();
                assert!(permit.try_admit(Some(1.0)).unwrap().is_ok());
                permit
            })
            .collect::<Vec<_>>();
        let queued_heavy = reg().enqueue(weighted("suite-4", heavy())).unwrap();
        assert_eq!(
            queued_heavy.try_admit(Some(1.0)).unwrap(),
            Err("cpu_weight"),
            "32 CPUs hold four 8-CPU gates"
        );
        // The host is hot: heavy gates hold on pressure, light ones admit.
        let hot = Some(100.0);
        assert_eq!(queued_heavy.try_admit(hot).unwrap(), Err("pressure"));
        let first = reg().enqueue(weighted("check-1", light())).unwrap();
        let second = reg().enqueue(weighted("check-2", light())).unwrap();
        let third = reg().enqueue(weighted("check-3", light())).unwrap();
        assert!(first.try_admit(hot).unwrap().is_ok());
        assert_eq!(first.slot(), None, "light gates hold no pinned slot");
        assert_eq!(first.cpus(), None);
        assert!(second.try_admit(hot).unwrap().is_ok());
        assert_eq!(third.try_admit(hot).unwrap(), Err("light_lane"));

        let snapshot = snapshot_for(&reg(), hot);
        assert_eq!(snapshot["active_slots"], 6);
        assert_eq!(snapshot["reserved_cpu_weight"], 32);
        assert_eq!(snapshot["light_lane"]["active"], 2);
        assert_eq!(snapshot["holders"][0]["cpu_weight"], 8);
        assert_eq!(snapshot["holders"][0]["weight_source"], "measured");
        let waiting = snapshot["waiting"].as_array().unwrap();
        assert_eq!(waiting[0]["cook_id"], "suite-4");
        assert_eq!(waiting[0]["hold"], "pressure");
        assert_eq!(waiting[1]["cook_id"], "check-3");
        assert_eq!(waiting[1]["light"], true);
        assert_eq!(waiting[1]["hold"], "light_lane");

        drop(first);
        assert!(third.try_admit(hot).unwrap().is_ok());
        drop(running);
        assert!(
            queued_heavy.try_admit(hot).unwrap().is_ok(),
            "light gates never hold heavy ones"
        );
    }

    /// An unseen gate reserves the default weight: an 18-CPU host runs six at
    /// once, and a lone gate is always admitted however hot the host.
    #[test]
    fn local_dispatch_gate_weight_unseen_gates_reserve_the_default_weight() {
        let root = tempfile::tempdir().unwrap();
        let reg = || Registry {
            cpus: 18,
            ..registry(root.path(), 9)
        };
        let unseen = || GateWeight::derive(&[], None, 18);
        assert_eq!(unseen().source, GateWeightSource::Default);
        let first = reg().enqueue(weighted("a", unseen())).unwrap();
        assert!(first.try_admit(Some(80.0)).unwrap().is_ok());
        let _running = (1..6)
            .map(|index| {
                let permit = reg()
                    .enqueue(weighted(&format!("b-{index}"), unseen()))
                    .unwrap();
                assert!(permit.try_admit(None).unwrap().is_ok());
                permit
            })
            .collect::<Vec<_>>();
        let seventh = reg().enqueue(weighted("c", unseen())).unwrap();
        assert_eq!(seventh.try_admit(None).unwrap(), Err("cpu_weight"));
        let hold = &snapshot_for(&reg(), None)["hold"];
        assert_eq!(hold["constraint"], "cpu_weight");
        assert_eq!(
            hold["detail"],
            format!("18 CPUs reserved + {} requested > 18 CPUs", unseen().cpus)
        );
    }

    #[test]
    fn concurrent_local_gates_share_slots_with_cook_providers() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let reg = || registry(root, 2);
        let provider = reg()
            .enqueue(claim("provider-cook", "provider-cook", "provider"))
            .unwrap();
        assert_eq!(provider.try_admit(None).unwrap(), Ok(()));
        let gate_count = 5;
        let first_poll = std::sync::Barrier::new(gate_count + 1);
        let release = std::sync::Barrier::new(gate_count + 1);
        std::thread::scope(|scope| {
            for n in 0..gate_count {
                let (first_poll, release, reg) = (&first_poll, &release, &reg);
                scope.spawn(move || {
                    let cook = format!("cook-{n}");
                    let permit = reg().enqueue(claim(&cook, &cook, "gate-1")).unwrap();
                    let decision = permit.try_admit(None).unwrap();
                    first_poll.wait();
                    release.wait();
                    assert!(
                        decision == Ok(())
                            || decision == Err("slots")
                            || decision == Err("queue_order")
                    );
                });
            }
            first_poll.wait();
            let snapshot = snapshot_for(&reg(), None);
            release.wait();
            assert_eq!(snapshot["active_slots"], 2, "{snapshot}");
            let waiting = snapshot["waiting"].as_array().unwrap();
            assert_eq!(waiting.len(), gate_count - 1);
            for (index, entry) in waiting.iter().enumerate() {
                assert_eq!(entry["queue_position"], index + 1);
                assert_eq!(entry["hold"], "slots");
            }
        });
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
        let snapshot = snapshot_for(&registry(root.path(), 1), None);
        assert_eq!(snapshot["active_slots"], 1);
        assert_eq!(snapshot["free_slots"], 0);
        assert_eq!(snapshot["waiting"][0]["cook_id"], "cook-b");
        assert_eq!(snapshot["waiting"][0]["queue_position"], 1);
        assert_eq!(snapshot["holders"][0]["cook_id"], "cook-a");
        drop(first);
        assert!(second.try_admit(None).unwrap().is_ok());
        assert_eq!(
            snapshot_for(&registry(root.path(), 1), None)["holders"][0]["cook_id"],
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

        let snapshot = snapshot_for(&registry(root.path(), 4), Some(26.77));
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

        let calm = snapshot_for(&registry(root.path(), 4), Some(1.0));
        assert_eq!(calm["admissible"], true);
        assert_eq!(calm["free_slots"], 3);
        assert!(calm["hold"].is_null());

        let full = snapshot_for(&registry(root.path(), 1), None);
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
        let snapshot = snapshot_for(&registry(root.path(), 4), None);
        assert_eq!(snapshot["active_slots"], 2);
        assert_eq!(snapshot["lab_charged_holders"], 1);
        assert_eq!(counted_holders_in(root.path()), 1);
        drop(bare);
        assert_eq!(counted_holders_in(root.path()), 0);
    }
}
