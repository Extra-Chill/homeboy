//! How many CPUs a host's work asks for, from cgroup accounting (#21172).
//!
//! The load average counts runnable tasks, so one job's 64 busy loops read as
//! 64 CPUs of load although the kernel gives that job no more than its fair
//! part. Here each job in the job tree counts for the CPU time it uses, scaled
//! up when it had to wait for a CPU, and never for more than its share.
//! Everything outside the job tree counts for the CPU time it uses.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{event_count, job_tree_service_dir, job_tree_unit, jobs_dir, own_cgroup_dir};
use super::{quota_cpus, JOBS_DIR};

/// Usage is averaged over at most this long, matching the PSI `avg10` window.
const WINDOW: Duration = Duration::from_secs(10);
/// A process with no recent sample measures over this long.
const FIRST_WINDOW: Duration = Duration::from_millis(200);
/// Callers within this long of a measurement share it.
const REMEASURE: Duration = Duration::from_secs(1);

/// Counters of the whole host and of each job at one moment.
#[derive(Debug, Clone)]
struct Sample {
    at: Instant,
    host_usec: u64,
    jobs_usec: u64,
    jobs: BTreeMap<OsString, JobSample>,
}

#[derive(Debug, Clone)]
struct JobSample {
    used_usec: u64,
    /// Part of the last ten seconds some task of the job waited for a CPU.
    stalled: f64,
    /// CPUs the job was granted or pinned to, when either is recorded.
    grant: Option<u64>,
    pinned: Option<usize>,
}

impl Sample {
    /// `None` when the kernel does not keep CPU usage and CPU pressure per
    /// cgroup here.
    fn read(jobs: &Path, cpus: usize) -> Option<Self> {
        cpu_stalled(jobs)?;
        let host = jobs
            .ancestors()
            .take_while(|dir| dir.join("cpu.stat").is_file())
            .last()?;
        let by_job = fs::read_dir(jobs)
            .ok()?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            // A job that ends during the read is skipped.
            .filter_map(|entry| {
                let dir = entry.path();
                let job = JobSample {
                    used_usec: cpu_used(&dir)?,
                    stalled: cpu_stalled(&dir)?,
                    grant: quota_cpus(&dir),
                    pinned: widest_pin(&dir, cpus),
                };
                Some((entry.file_name(), job))
            })
            .collect();
        Some(Self {
            at: Instant::now(),
            host_usec: cpu_used(host)?,
            jobs_usec: cpu_used(jobs)?,
            jobs: by_job,
        })
    }

    /// CPUs asked for since `base`, on a host whose default share is `share`.
    fn demand_since(&self, base: &Self, share: usize) -> f64 {
        let elapsed = (self.at - base.at).as_micros().max(1) as f64;
        let host = self.host_usec.saturating_sub(base.host_usec);
        let in_jobs = self.jobs_usec.saturating_sub(base.jobs_usec);
        let outside = host.saturating_sub(in_jobs) as f64 / elapsed;
        self.jobs.iter().fold(outside, |total, (name, job)| {
            // A job the base does not know started from zero after it.
            let before = base.jobs.get(name).map_or(0, |job| job.used_usec);
            let used = job.used_usec.saturating_sub(before) as f64 / elapsed;
            // A job that waited part of the time would have used that much more.
            let wanted = used / (1.0 - job.stalled.clamp(0.0, 0.99));
            let share = job.grant.map_or_else(
                || job.pinned.map_or(share, |pinned| pinned.max(share)) as f64,
                |grant| grant as f64,
            );
            total + wanted.min(share)
        })
    }
}

#[derive(Default)]
struct History {
    samples: VecDeque<Sample>,
    measured: Option<(Instant, f64)>,
}

static HISTORY: Mutex<History> = Mutex::new(History {
    samples: VecDeque::new(),
    measured: None,
});

/// CPUs this host's work asks for, or `None` when this process cannot find a
/// job tree with per-cgroup CPU accounting. The first call in a while blocks
/// for [`FIRST_WINDOW`].
pub fn cpu_demand() -> Option<f64> {
    let jobs = job_tree()?;
    let cpus = crate::host_load::host_cpu_count();
    let mut history = HISTORY.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, demand)) = history.measured.filter(|(at, _)| at.elapsed() < REMEASURE) {
        return Some(demand);
    }
    history
        .samples
        .retain(|sample| sample.at.elapsed() <= WINDOW);
    if history.samples.is_empty() {
        history.samples.push_back(Sample::read(&jobs, cpus)?);
        std::thread::sleep(FIRST_WINDOW);
    }
    let now = Sample::read(&jobs, cpus)?;
    let share = crate::lab_capacity::cpu_share::default_cpu_share(cpus);
    let demand = now.demand_since(history.samples.front()?, share);
    history.measured = Some((now.at, demand));
    history.samples.push_back(now);
    Some(demand)
}

/// The job tree this process can see: the one it delegated, the one it runs
/// in, or the one its environment names.
fn job_tree() -> Option<PathBuf> {
    if let Some(jobs) = jobs_dir() {
        return Some(jobs.to_path_buf());
    }
    let own = own_cgroup_dir()?;
    if let Some(jobs) = own
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == JOBS_DIR))
    {
        return Some(jobs.to_path_buf());
    }
    Some(job_tree_service_dir(&own, &job_tree_unit()?)?.join(JOBS_DIR))
}

fn cpu_used(dir: &Path) -> Option<u64> {
    event_count(
        &fs::read_to_string(dir.join("cpu.stat")).ok()?,
        "usage_usec",
    )
}

/// The `some avg10` CPU pressure of a cgroup, as a fraction.
fn cpu_stalled(dir: &Path) -> Option<f64> {
    let pressure = fs::read_to_string(dir.join("cpu.pressure")).ok()?;
    let percent: f64 = pressure
        .lines()
        .find(|line| line.starts_with("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()?;
    Some(percent / 100.0)
}

/// The widest CPU set a member is pinned to. Unpinned members say nothing
/// about the job's share.
fn widest_pin(dir: &Path, cpus: usize) -> Option<usize> {
    fs::read_to_string(dir.join("cgroup.procs"))
        .ok()?
        .lines()
        .filter_map(|pid| pid.trim().parse().ok())
        .map(|pid| crate::lab_capacity::process_cpus(pid).len())
        .filter(|width| (1..cpus).contains(width))
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab_capacity::{weighted_gate_admission_reason, GateHost, GATE_LOAD_REASON};

    const CPUS: usize = 32;
    const SHARE: usize = 8;

    /// A cgroup tree of plain files, whose counters advance by one second of
    /// the given CPU use between two samples.
    struct Tree(tempfile::TempDir);

    impl Tree {
        fn write(&self, group: &str, usec: u64, stalled: u32) {
            let dir = self.0.path().join(group);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cpu.stat"), format!("usage_usec {usec}\n")).unwrap();
            fs::write(
                dir.join("cpu.pressure"),
                format!("some avg10={stalled}.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
            )
            .unwrap();
        }

        /// Demand after one second in which each job used `(CPUs, stall %)`
        /// and the rest of the host used `outside` CPUs.
        fn demand(jobs: &[(f64, u32)], outside: f64, cpu_max: Option<&str>) -> f64 {
            let tree = Self(tempfile::tempdir().unwrap());
            let usec = |cpus: f64| (cpus * 1_000_000.0) as u64;
            let sample = |second: f64| {
                let in_jobs: f64 = jobs.iter().map(|(used, _)| used).sum();
                tree.write("", usec(100.0 + (in_jobs + outside) * second), 0);
                tree.write("unit", usec(in_jobs * second), 0);
                tree.write("unit/jobs", usec(in_jobs * second), 0);
                for (index, (used, stalled)) in jobs.iter().enumerate() {
                    let group = format!("unit/jobs/job-{index}");
                    tree.write(&group, usec(used * second), *stalled);
                    if let Some(max) = cpu_max {
                        fs::write(tree.0.path().join(group).join("cpu.max"), max).unwrap();
                    }
                }
                Sample::read(&tree.0.path().join("unit/jobs"), CPUS).unwrap()
            };
            let base = sample(0.0);
            let mut now = sample(1.0);
            now.at = base.at + Duration::from_secs(1);
            now.demand_since(&base, SHARE)
        }
    }

    fn gate_hold(demand: f64) -> Option<&'static str> {
        let host = GateHost {
            cpus: CPUS,
            cpu_demand: Some(demand),
        };
        weighted_gate_admission_reason(&host, 3, 3, false)
    }

    /// #21172: 64 busy loops in one job kept load at 126 on 32 CPUs and held
    /// every other job's gate.
    #[test]
    fn one_saturating_job_counts_for_its_share_and_several_hold_gates() {
        let one = Tree::demand(&[(29.0, 100), (2.0, 20)], 0.5, None);
        assert!((one - 11.0).abs() < 0.01, "{one}");
        assert_eq!(gate_hold(one), None);

        let several = Tree::demand(&[(7.9, 100); 4], 0.3, None);
        assert!((several - 32.3).abs() < 0.01, "{several}");
        assert_eq!(gate_hold(several), Some(GATE_LOAD_REASON));

        // Several idle or modest jobs are not a saturated host.
        assert_eq!(gate_hold(Tree::demand(&[(1.0, 5); 12], 1.0, None)), None);
        // Work outside the job tree has no share to cap it.
        let outside = Tree::demand(&[(3.0, 60)], 28.0, None);
        assert_eq!(gate_hold(outside), Some(GATE_LOAD_REASON));
        // An explicit grant is the job's share, wider or narrower.
        let granted = Tree::demand(&[(16.0, 100)], 0.0, Some("1600000 100000"));
        assert!((granted - 16.0).abs() < 0.01, "{granted}");
    }

    #[test]
    fn a_tree_without_cpu_pressure_has_no_demand() {
        let tree = Tree(tempfile::tempdir().unwrap());
        tree.write("jobs", 1, 0);
        fs::remove_file(tree.0.path().join("jobs/cpu.pressure")).unwrap();
        assert!(Sample::read(&tree.0.path().join("jobs"), CPUS).is_none());
    }
}
