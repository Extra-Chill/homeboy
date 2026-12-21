//! Sample runner and non-job storage traffic off the HTTP request path.

use super::runner_exec_driver::RunnerChildIdentity;
use crate::runner_pressure::{PressureConsumers, PressureThresholds, RunnerPressure};
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

static LATEST: Mutex<Option<PressureConsumers>> = Mutex::new(None);

pub(super) fn pressure() -> RunnerPressure {
    let mut pressure = crate::runner_pressure::sample(&PressureThresholds::default());
    pressure.top_consumers = LATEST.lock().expect("runner consumer snapshot").clone();
    pressure
}

type Roots = HashMap<Uuid, (RunnerChildIdentity, String)>;
static ROOTS: std::sync::LazyLock<Mutex<Roots>> = std::sync::LazyLock::new(Default::default);

pub(super) struct JobRegistration(pub Uuid);

impl JobRegistration {
    pub(super) fn started(&self, root: RunnerChildIdentity, name: String) {
        ROOTS
            .lock()
            .expect("runner roots")
            .insert(self.0, (root, name));
    }
}

impl Drop for JobRegistration {
    fn drop(&mut self) {
        ROOTS.lock().expect("runner roots").remove(&self.0);
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn sample_loop(_: std::sync::mpsc::Receiver<()>) {}

#[cfg(target_os = "linux")]
pub(super) use linux::sample_loop;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::process_io::ProcessIo;
    use crate::runner_pressure::PressureConsumer;
    use std::fs;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    const ACTIVE_INTERVAL: Duration = Duration::from_secs(2);
    // Keep outside-job attribution available at idle without walking all of
    // /proc every two seconds when there are no job trees to sample.
    const IDLE_INTERVAL: Duration = Duration::from_secs(10);
    const SCAN_BUDGET: Duration = Duration::from_millis(250);
    const ENTRY_LIMIT: usize = 16_384;
    const TOP_LIMIT: usize = 5;

    struct Process {
        pid: u32,
        start: u64,
        parent: u32,
        group: u32,
        name: String,
        io: Option<ProcessIo>,
    }

    impl Process {
        fn read(pid: u32) -> Option<Self> {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (name, fields) = stat.split_once('(')?.1.rsplit_once(") ")?;
            let mut fields = fields.split_whitespace();
            // Reaping a job transfers its I/O into the daemon's procfs totals.
            // Keep that out of outside_jobs; job trees still use cumulative
            // procfs counters as a fallback when cgroup accounting is absent.
            let io = if pid == std::process::id() {
                ProcessIo::read_self()
            } else {
                ProcessIo::read(pid)
            };
            Some(Self {
                pid,
                name: name.chars().filter(|c| !c.is_control()).collect(),
                parent: fields.nth(1)?.parse().ok()?,
                group: fields.next()?.parse().ok()?,
                start: fields.nth(16)?.parse().ok()?,
                io,
            })
        }
    }

    type Counters<K> = HashMap<K, ProcessIo>;

    #[derive(Default)]
    struct Sample {
        processes: Counters<(u32, u64)>,
        job_totals: Counters<Uuid>,
    }

    pub(in crate::daemon) fn sample_loop(stop: Receiver<()>) {
        let mut previous = Sample::default();
        let mut last = None;
        loop {
            let now = Instant::now();
            let roots = ROOTS.lock().expect("runner roots").clone();
            let interval = if roots.is_empty() {
                IDLE_INTERVAL
            } else {
                ACTIVE_INTERVAL
            };
            if last.is_none_or(|last| now.duration_since(last) >= interval) {
                let (sample, mut consumers) = scan(&previous, last, &roots);
                consumers.sampled_at = chrono::Utc::now().to_rfc3339();
                *LATEST.lock().expect("runner consumer snapshot") = last.map(|_| consumers);
                previous = sample;
                last = Some(now);
            }
            // Check the in-memory registry at the active cadence even when
            // idle, so a new job does not wait for the next idle scan.
            if stop.recv_timeout(ACTIVE_INTERVAL) != Err(RecvTimeoutError::Timeout) {
                break;
            }
        }
    }

    fn scan(
        previous: &Sample,
        last: Option<Instant>,
        roots: &Roots,
    ) -> (Sample, PressureConsumers) {
        let deadline = Instant::now() + SCAN_BUDGET;
        let mut report = PressureConsumers {
            window_ms: last.map_or(0, |last| last.elapsed().as_millis() as u64),
            ..Default::default()
        };
        let mut processes = HashMap::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for (index, entry) in entries.flatten().enumerate() {
                if index >= ENTRY_LIMIT || Instant::now() >= deadline {
                    report.partial = true;
                    break;
                }
                if let Some(process) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .and_then(Process::read)
                {
                    report.partial |= process.io.is_none();
                    processes.insert(process.pid, process);
                }
            }
        } else {
            report.partial = true;
        }
        let mut membership = HashMap::new();
        let mut groups = HashMap::new();
        let mut current = Sample::default();
        let mut cgroups = std::collections::HashSet::new();
        for (id, (root, _)) in roots {
            if processes
                .get(&root.pid)
                .is_none_or(|process| Some(process.start) != root.starttime_ticks())
            {
                continue;
            }
            membership.insert(root.pid, *id);
            if let Some(group) = root.process_group_id {
                groups.insert(group, *id);
            }
            if let Some(io) = crate::job_cgroup::jobs_dir()
                .and_then(|dir| fs::read_to_string(dir.join(id.to_string()).join("io.stat")).ok())
            {
                let (read_bytes, write_bytes) = crate::job_cgroup::io_bytes(&io);
                let io = ProcessIo {
                    read_bytes,
                    write_bytes,
                };
                cgroups.insert(*id);
                current.job_totals.insert(*id, io);
                if let Some(members) = crate::job_cgroup::jobs_dir().and_then(|dir| {
                    fs::read_to_string(dir.join(id.to_string()).join("cgroup.procs")).ok()
                }) {
                    for pid in members.lines().filter_map(|line| line.parse().ok()) {
                        membership.insert(pid, *id);
                    }
                }
            }
        }
        // Walk down from each job root once. Process groups also capture
        // reparented children of the durable wrapper.
        let mut children = HashMap::<u32, Vec<u32>>::new();
        for process in processes.values() {
            children
                .entry(process.parent)
                .or_default()
                .push(process.pid);
            if let Some(id) = groups.get(&process.group) {
                membership.entry(process.pid).or_insert(*id);
            }
        }
        let mut pending: Vec<_> = membership.iter().map(|(&pid, &id)| (pid, id)).collect();
        while let Some((pid, id)) = pending.pop() {
            for child in children.get(&pid).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) = membership.entry(*child) {
                    entry.insert(id);
                    pending.push((*child, id));
                }
            }
        }
        for process in processes.into_values() {
            let Some(io) = process.io else { continue };
            let key = (process.pid, process.start);
            current.processes.insert(key, io);
            if let Some(id) = membership.get(&process.pid) {
                if !cgroups.contains(id) {
                    let total = current.job_totals.entry(*id).or_default();
                    *total = total.plus(io);
                }
            } else if let Some(before) = previous.processes.get(&key) {
                push_consumer(
                    &mut report.outside_jobs,
                    process.name,
                    None,
                    Some(process.pid),
                    io.since(*before),
                );
            }
        }
        for (id, io) in &mut current.job_totals {
            // Waited children roll into the parent's counters; differencing
            // the tree total avoids treating that transfer as fresh writes.
            let before = previous.job_totals.get(id).copied().unwrap_or_default();
            push_consumer(
                &mut report.jobs,
                roots[id].1.clone(),
                Some(*id),
                None,
                io.since(before),
            );
            *io = io.max(before);
        }
        (current, report)
    }

    #[test]
    fn daemon_process_sample_excludes_waited_child_writes() {
        // The system temp directory can be tmpfs, which does not charge
        // storage I/O. Use the checkout's filesystem for the workload.
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let file = dir.path().join("child-writes");
        let pid = std::process::id();
        let sample = || Process::read(pid).unwrap().io.unwrap();
        let procfs_before = ProcessIo::read(pid).unwrap();
        let daemon_before = sample();
        let child = std::process::Command::new("dd")
            .args(["if=/dev/zero", "bs=1048576", "count=8", "conv=fsync"])
            .arg(format!("of={}", file.display()))
            .output()
            .unwrap();
        assert!(child.status.success(), "{:?}", child.stderr);
        let daemon = sample().since(daemon_before).write_bytes;
        let procfs = ProcessIo::read(pid)
            .unwrap()
            .since(procfs_before)
            .write_bytes;
        eprintln!("one reaped 8 MiB workload: procfs={procfs}, daemon-only={daemon}");
        assert!(procfs.saturating_sub(daemon) >= 4 * 1024 * 1024);
    }

    fn push_consumer(
        top: &mut Vec<PressureConsumer>,
        name: String,
        job_id: Option<Uuid>,
        pid: Option<u32>,
        io: ProcessIo,
    ) {
        if io.write_bytes == 0 && io.read_bytes == 0 {
            return;
        }
        top.push(PressureConsumer {
            name,
            job_id,
            pid,
            io_read_bytes: io.read_bytes,
            io_write_bytes: io.write_bytes,
        });
        top.sort_by_key(|row| {
            (
                std::cmp::Reverse(row.io_write_bytes),
                std::cmp::Reverse(row.io_read_bytes),
                row.job_id,
                row.pid,
            )
        });
        top.truncate(TOP_LIMIT);
    }
}
