//! Kernel-enforced per-job cgroups (#18418, #18449).
//!
//! One primitive for every job the daemon runs: runner jobs and workflow step
//! jobs each join their own cgroup through it.
//!
//! The job tree lives in its own delegated unit, not the daemon's
//! (#18493): `HOMEBOY_JOB_CGROUP_UNIT` names a sibling unit rendered with
//! `Delegate=yes` and `DelegateSubgroup=holder`, whose only process sleeps in
//! its `holder/` leaf. The daemon prepares `jobs/` there, whose `memory.max`
//! is the host budget: runner jobs together can never OOM the host, and an
//! OOM stays inside `jobs/`. Each job joins its own `jobs/<job-id>/` cgroup
//! before exec, so no descendant escapes it by changing session or process
//! group, and stopping the job is `cgroup.kill`.
//!
//! Jobs outlive a daemon restart, so their tree must not sit in the daemon's
//! unit: systemd spawns a starting service into its unit's root cgroup, which
//! cgroup v2 refuses while that root has controllers enabled for a populated
//! subtree. The holder unit is never restarted by an upgrade.
//!
//! Moving a process between cgroups requires write access to `cgroup.procs`
//! of the *common ancestor* of the source and destination (cgroup v2
//! "Delegation Containment"). That ancestor must be owned by the service
//! user, which gives two supported recipes:
//!
//! - **User manager, sibling job tree unit** (the Lab runner): the daemon runs
//!   under `user@UID.service`, and `HOMEBOY_JOB_CGROUP_UNIT` names a sibling
//!   unit with `Delegate=yes` and `DelegateSubgroup=holder`. The common
//!   ancestor is a user-owned slice of the user manager.
//! - **System manager, self-delegated daemon unit** (systemd >= 254). A sibling
//!   unit does not work under the system manager with `User=`: the common
//!   ancestor is a root-owned slice. Instead delegate the daemon's own unit:
//!
//!   ```text
//!   Delegate=yes
//!   DelegateSubgroup=daemon
//!   KillMode=process
//!   Environment=HOMEBOY_JOB_CGROUP_UNIT=<own unit>
//!   ```
//!
//!   The daemon runs in `<unit>/daemon` and the job tree is `<unit>/jobs`, so
//!   the common ancestor is the delegated unit cgroup the service user owns.
//!   `DelegateSubgroup=` starts every new main process in the leaf, never the
//!   unit root, and `KillMode=process` lets jobs outlive a daemon restart.
//!
//! At startup the daemon proves it can migrate a probe child into
//! `jobs/.probe-<uuid>/`. When delegation or that probe fails, runner jobs
//! keep the sampled process-tree guard and step jobs keep their process-tree
//! stop.

mod counters;
mod cpu_demand;
pub use counters::JobCgroupCounters;
pub(crate) use cpu_demand::cpu_observation;

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const CONTROLLERS: &str = "+memory +pids";
const CPU_PERIOD_USEC: u64 = 100_000;
const JOB_CPU_WEIGHT: &str = "100";
const EXEC_CPU_WEIGHT: u64 = 20;
const OPTIONAL_CONTROLLERS: &str = "+io";
/// Names the delegated sibling unit that holds the job tree.
pub const JOB_TREE_UNIT_ENV: &str = "HOMEBOY_JOB_CGROUP_UNIT";
/// The leaf the job tree unit's own process runs in (`DelegateSubgroup=`).
pub const HOLDER_LEAF: &str = "holder";
/// The parent of every job cgroup; its `memory.max` is the host budget.
pub const JOBS_DIR: &str = "jobs";
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_POLL: Duration = Duration::from_millis(10);
/// The `pids` controller counts tasks (threads), while the guard limit counts
/// processes, and a headless browser or Node process holds 10 to 30 threads.
/// `pids.max` is a fork-bomb backstop at this many tasks per allowed process;
/// the sampler enforces the process count itself.
pub const TASKS_PER_PROCESS: u64 = 32;

static DELEGATION: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Prepare `jobs/` in the job tree unit's cgroup, once per process. Returns the `jobs/` directory, or why jobs fall back to their
/// process-tree stop.
pub fn initialize(jobs_memory_max: u64) -> Result<&'static Path, String> {
    DELEGATION
        .get_or_init(|| delegate(jobs_memory_max))
        .as_deref()
        .map_err(String::clone)
}

/// The `jobs/` directory once [`initialize`] delegated this daemon's cgroup.
pub fn jobs_dir() -> Option<&'static Path> {
    delegated(&DELEGATION)
}

fn delegated(cell: &OnceLock<Result<PathBuf, String>>) -> Option<&Path> {
    cell.get()?.as_deref().ok()
}

fn job_tree_unit() -> Option<String> {
    std::env::var(JOB_TREE_UNIT_ENV)
        .ok()
        .filter(|unit| unit.ends_with(".service") && !unit.contains('/'))
}

fn delegate(jobs_memory_max: u64) -> Result<PathBuf, String> {
    let unit = job_tree_unit()
        .ok_or_else(|| format!("{JOB_TREE_UNIT_ENV} does not name a job tree unit"))?;
    let own = own_cgroup_dir()
        .ok_or("cgroup v2 is not mounted or this process's cgroup is unreadable")?;
    let service = job_tree_service_dir(&own, &unit).ok_or("this process's cgroup has no parent")?;
    delegate_in(&service, jobs_memory_max, probe_migration)
}

/// The delegated cgroup that holds `jobs/`, given this daemon's own cgroup.
///
/// When `unit` is the unit containing the daemon's own leaf
/// (`.../<unit>/<leaf>`), the daemon unit is self-delegated and `jobs/` sits
/// beside the leaf in the unit cgroup. Otherwise `unit` is a sibling job tree
/// unit of the daemon's own cgroup.
pub fn job_tree_service_dir(own: &Path, unit: &str) -> Option<PathBuf> {
    let parent = own.parent()?;
    if parent.file_name().is_some_and(|name| name == unit) {
        Some(parent.to_path_buf())
    } else {
        Some(parent.join(unit))
    }
}

/// Prepare `jobs/` in the delegated `service` cgroup and prove, through
/// `probe`, that this process can migrate a child into it.
fn delegate_in(
    service: &Path,
    jobs_memory_max: u64,
    probe: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let controllers = read(&service.join("cgroup.controllers"))?;
    for controller in ["memory", "pids"] {
        if !controllers
            .split_whitespace()
            .any(|name| name == controller)
        {
            return Err(format!(
                "the {controller} controller is not delegated to {}",
                service.display()
            ));
        }
    }
    if !read(&service.join("cgroup.procs"))?.trim().is_empty() {
        return Err(format!(
            "{} holds processes in its root; its unit must run them in a `DelegateSubgroup=` leaf",
            service.display()
        ));
    }
    write(&service.join("cgroup.subtree_control"), CONTROLLERS)?;
    let jobs = service.join(JOBS_DIR);
    create_dir(&jobs)?;
    write(&jobs.join("cgroup.subtree_control"), CONTROLLERS)?;
    // CPU delegation can fail independently (e.g. a parent omitted it).
    if controllers.split_whitespace().any(|name| name == "cpu") {
        for cgroup in [service, jobs.as_path()] {
            if let Err(error) = fs::write(cgroup.join("cgroup.subtree_control"), "+cpu") {
                crate::log_status!("job-cgroup", "CPU grants unavailable: {error}");
                break;
            }
        }
    }
    // `io.stat` is usage evidence, not a limit: enable it where delegated.
    for cgroup in [service, jobs.as_path()] {
        let _ = fs::write(cgroup.join("cgroup.subtree_control"), OPTIONAL_CONTROLLERS);
    }
    write(&jobs.join("memory.max"), &limit_value(jobs_memory_max))?;
    match fs::write(jobs.join("memory.swap.max"), "0") {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(format!(
                "write {}: {error}",
                jobs.join("memory.swap.max").display()
            ))
        }
        _ => {}
    }
    // Remove empty job cgroups a previous daemon left; populated ones belong
    // to jobs that outlived it and refuse removal. Only `jobs/` is touched, so
    // a self-delegated daemon's own leaf beside it is never removed.
    for entry in fs::read_dir(&jobs).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            let _ = fs::remove_dir(entry.path());
        }
    }
    probe(&jobs).map_err(|reason| {
        format!(
            "cannot migrate processes into {}: {reason}; the daemon and its job tree need a common ancestor cgroup the service user owns",
            jobs.display()
        )
    })?;
    Ok(jobs)
}

/// Spawn a short-lived child that joins `jobs/.probe-<uuid>/` through the
/// same pre-exec path every job uses, reap it, and remove the probe cgroup.
fn probe_migration(jobs: &Path) -> Result<(), String> {
    let probe = jobs.join(format!(".probe-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&probe).map_err(|error| format!("create {}: {error}", probe.display()))?;
    let result = (|| {
        let procs = fs::OpenOptions::new()
            .write(true)
            .open(probe.join("cgroup.procs"))
            .map_err(|error| error.to_string())?;
        let mut command = Command::new("/bin/true");
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        join_fd_before_exec(&mut command, procs.as_raw_fd());
        let status = command.status().map_err(|error| error.to_string())?;
        drop(procs);
        if status.success() {
            Ok(())
        } else {
            Err(format!("probe child exited with {status}"))
        }
    })();
    // The reaped child may leave the cgroup a moment after `wait` returns.
    let deadline = Instant::now() + Duration::from_secs(1);
    while fs::remove_dir(&probe).is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
        && Instant::now() < deadline
    {
        std::thread::sleep(DRAIN_POLL);
    }
    result
}

/// Make a spawned child write `0` to the `cgroup.procs` behind `fd` between
/// fork and exec, migrating itself into that cgroup.
fn join_fd_before_exec(command: &mut Command, fd: std::os::fd::RawFd) {
    // SAFETY: only async-signal-safe write(2) runs between fork and exec;
    // writing `0` to `cgroup.procs` migrates the writing process.
    unsafe {
        command.pre_exec(move || {
            if libc::write(fd, b"0".as_ptr().cast(), 1) == 1 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

/// This process's cgroup v2 directory.
pub fn own_cgroup_dir() -> Option<PathBuf> {
    process_cgroup_dir("self")
}

/// The cgroup v2 directory of `/proc/<process>`, resolved through this
/// process's cgroup mount.
fn process_cgroup_dir(process: &str) -> Option<PathBuf> {
    cgroup_dir_from(
        &fs::read_to_string(format!("/proc/{process}/cgroup")).ok()?,
        &fs::read_to_string("/proc/self/mountinfo").ok()?,
    )
}

/// The cgroup v2 directory named by a `/proc/<pid>/cgroup` listing, resolved
/// through the cgroup v2 mount in a mountinfo listing.
pub fn cgroup_dir_from(membership: &str, mountinfo: &str) -> Option<PathBuf> {
    let membership = cgroup_v2_membership_path(membership)?;
    let (mount_root, mount_point) = cgroup_v2_mount(mountinfo)?;
    Some(Path::new(&mount_point).join(cgroup_relative_to_mount(&membership, &mount_root)?))
}

/// The cgroup v2 path in a `/proc/<pid>/cgroup` membership listing.
pub fn cgroup_v2_membership_path(membership: &str) -> Option<String> {
    membership.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        (fields.next() == Some("0") && fields.next() == Some(""))
            .then(|| fields.next())
            .flatten()
            .map(str::to_string)
    })
}

/// The cgroup v2 mount's `(root, mount point)` in a mountinfo listing.
pub fn cgroup_v2_mount(mountinfo: &str) -> Option<(String, String)> {
    mountinfo.lines().find_map(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let separator = fields.iter().position(|field| *field == "-")?;
        (fields.get(separator + 1) == Some(&"cgroup2"))
            .then(|| Some((fields.get(3)?.to_string(), fields.get(4)?.to_string())))
            .flatten()
    })
}

/// A cgroup membership path relative to its mount root, refusing any path
/// that leaves it.
pub fn cgroup_relative_to_mount(membership: &str, mount_root: &str) -> Option<PathBuf> {
    let mount_root = mount_root.trim_end_matches('/');
    let relative = if mount_root.is_empty() {
        membership.trim_start_matches('/')
    } else {
        membership
            .strip_prefix(mount_root)?
            .strip_prefix('/')
            .unwrap_or("")
    };
    let relative = Path::new(relative);
    relative
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
        .then(|| relative.to_path_buf())
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("read {}: {error}", path.display()))
}

fn write(path: &Path, value: &str) -> Result<(), String> {
    fs::write(path, value).map_err(|error| format!("write {}: {error}", path.display()))
}

fn create_dir(path: &Path) -> Result<(), String> {
    match fs::create_dir(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            Err(format!("create {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

/// A limit of `0` disables the guard, so the kernel limit is `max`.
fn limit_value(limit: u64) -> String {
    if limit == 0 {
        "max".to_string()
    } else {
        limit.to_string()
    }
}

/// One job's own cgroup. Dropping it kills and removes the cgroup.
#[derive(Debug)]
pub struct JobCgroup {
    dir: PathBuf,
    procs: fs::File,
    stopped: AtomicBool,
}

impl JobCgroup {
    /// Create `jobs/<job-id>/`, or `None` when this daemon has no delegated
    /// cgroup subtree. `jobs/` admits `concurrency` jobs at the per-job
    /// process limit.
    pub fn create(
        job_id: Option<&str>,
        process_count_limit: u64,
        concurrency: u64,
    ) -> io::Result<Option<Self>> {
        let Some(jobs) = jobs_dir() else {
            return Ok(None);
        };
        fs::write(
            jobs.join("pids.max"),
            limit_value(task_limit(process_count_limit).saturating_mul(concurrency.max(1))),
        )?;
        Self::create_in(jobs, job_id, process_count_limit)
    }

    /// Create `jobs/<job-id>/` without a process limit of its own, leaving the
    /// `jobs/` budget runner jobs set untouched. `None` without delegation.
    pub fn create_unlimited(job_id: &str) -> io::Result<Option<Self>> {
        match jobs_dir() {
            Some(jobs) => Self::create_in(jobs, Some(job_id), 0),
            None => Ok(None),
        }
    }

    /// The job cgroup `pid` runs in, for a successor daemon that re-adopts a
    /// job it did not start. `None` without delegation or when `pid` is not a
    /// member of a job cgroup.
    pub fn of_process(pid: u32) -> io::Result<Option<Self>> {
        let Some(jobs) = jobs_dir() else {
            return Ok(None);
        };
        let Some(dir) = process_cgroup_dir(&pid.to_string()) else {
            return Ok(None);
        };
        if dir.parent() != Some(jobs) {
            return Ok(None);
        }
        let procs = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("cgroup.procs"))?;
        Ok(Some(Self {
            dir,
            procs,
            stopped: AtomicBool::new(false),
        }))
    }

    /// Configure a runner's existing admission cgroup before spawning its child.
    pub fn configure_runner(&self, process_limit: u64, concurrency: u64) -> io::Result<()> {
        if let Some(jobs) = self.dir.parent() {
            fs::write(
                jobs.join("pids.max"),
                limit_value(task_limit(process_limit).saturating_mul(concurrency.max(1))),
            )?;
        }
        fs::write(
            self.dir.join("pids.max"),
            limit_value(task_limit(process_limit)),
        )
    }

    /// Re-open only the cgroup named for this job, even after its root exits.
    pub fn for_job(job_id: &str) -> io::Result<Option<Self>> {
        if job_id.is_empty()
            || !job_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Ok(None);
        }
        let Some(jobs) = jobs_dir() else {
            return Ok(None);
        };
        let dir = jobs.join(job_id);
        let procs = match fs::OpenOptions::new()
            .write(true)
            .open(dir.join("cgroup.procs"))
        {
            Ok(procs) => procs,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            dir,
            procs,
            stopped: AtomicBool::new(false),
        }))
    }

    /// Snapshot members before teardown; sessions and nohup do not escape a cgroup.
    /// Report only after successful teardown, never claim a failed kill succeeded.
    pub fn stop_with_evidence(&self) -> io::Result<Option<String>> {
        let members = self.members();
        let descriptions = members
            .iter()
            .map(|pid| {
                let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
                    .unwrap_or_else(|_| "unknown".to_string());
                format!("{pid} {}", comm.trim().replace(['\n', '\r'], " "))
            })
            .collect::<Vec<_>>();
        self.stop()?;
        Ok((!members.is_empty()).then(|| {
            format!(
            "killed {} leftover process(es) in job cgroup: {}; use --detach for long-running work",
            members.len(), descriptions.join(", ")
        )
        }))
    }

    fn create_in(
        jobs: &Path,
        job_id: Option<&str>,
        process_count_limit: u64,
    ) -> io::Result<Option<Self>> {
        let name = job_id
            .filter(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            })
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut dir = jobs.join(&name);
        if let Err(error) = fs::create_dir(&dir) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            dir = jobs.join(format!("{name}-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir)?;
        }
        let configured = (|| {
            fs::write(
                dir.join("pids.max"),
                limit_value(task_limit(process_count_limit)),
            )?;
            fs::write(dir.join("memory.oom.group"), "1")?;
            // std opens with O_CLOEXEC, so the job never inherits it.
            fs::OpenOptions::new()
                .write(true)
                .open(dir.join("cgroup.procs"))
        })();
        match configured {
            Ok(procs) => Ok(Some(Self {
                dir,
                procs,
                stopped: AtomicBool::new(false),
            })),
            Err(error) => {
                let _ = fs::remove_dir(&dir);
                Err(error)
            }
        }
    }

    /// Make the spawned child join this cgroup between fork and exec, so the
    /// job and every descendant are members from their first instruction.
    pub fn join_before_exec(&self, command: &mut Command) {
        join_fd_before_exec(command, self.procs.as_raw_fd());
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// SIGKILL every member at once; the kernel refuses forks that race it.
    pub fn kill(&self) {
        // Never signal snapshot PIDs: they can exit and be reused outside this
        // cgroup. The kernel operation is scoped to this job even across races.
        let _ = fs::write(self.dir.join("cgroup.kill"), "1");
    }

    /// Kill every member, wait until the cgroup is empty, and remove it.
    pub fn stop(&self) -> io::Result<()> {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        loop {
            self.kill();
            if !self.populated() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "job cgroup {} stayed populated after cgroup.kill",
                        self.dir.display()
                    ),
                ));
            }
            std::thread::sleep(DRAIN_POLL);
        }
        loop {
            match fs::remove_dir(&self.dir) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => std::thread::sleep(DRAIN_POLL),
            }
        }
    }

    fn populated(&self) -> bool {
        fs::read_to_string(self.dir.join("cgroup.events")).is_ok_and(|events| {
            event_count(&events, "populated").is_some_and(|populated| populated > 0)
        })
    }

    /// Every process in the job, whatever its session or process group.
    pub fn members(&self) -> Vec<i32> {
        fs::read_to_string(self.dir.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|pid| pid.trim().parse().ok())
            .collect()
    }

    pub fn cpu_grant(&self) -> homeboy_engine_primitives::resource_usage::CpuGrant {
        self.cpu_grant_from(&self.counters())
    }

    pub fn cpu_grant_from(&self, counters: &JobCgroupCounters) -> CpuGrant {
        cpu_grant(
            &self.dir,
            counters.cpu_nr_throttled,
            counters.cpu_throttled_usec,
        )
    }

    pub fn counters(&self) -> JobCgroupCounters {
        let value = |name: &str| read_u64(&self.dir.join(name));
        let memory_events = fs::read_to_string(self.dir.join("memory.events")).ok();
        let pids_events = fs::read_to_string(self.dir.join("pids.events")).ok();
        let cpu_stat = fs::read_to_string(self.dir.join("cpu.stat")).ok();
        let cpu = |name: &str| cpu_stat.as_deref().and_then(|stat| event_count(stat, name));
        let io = fs::read_to_string(self.dir.join("io.stat"))
            .ok()
            .map(|stat| io_bytes(&stat));
        JobCgroupCounters {
            // The budget is enforced on `jobs/`, the job's parent.
            memory_limit: self
                .dir
                .parent()
                .and_then(|jobs| read_u64(&jobs.join("memory.max"))),
            memory_current: value("memory.current"),
            memory_peak: value("memory.peak"),
            oom_kill: memory_events
                .as_deref()
                .and_then(|events| event_count(events, "oom_kill")),
            pids_limit: value("pids.max"),
            pids_current: value("pids.current"),
            pids_peak: value("pids.peak"),
            pids_max_events: pids_events
                .as_deref()
                .and_then(|events| event_count(events, "max")),
            cpu_usage_usec: cpu("usage_usec"),
            cpu_user_usec: cpu("user_usec"),
            cpu_system_usec: cpu("system_usec"),
            cpu_nr_throttled: cpu("nr_throttled"),
            cpu_throttled_usec: cpu("throttled_usec"),
            io_read_bytes: io.map(|(read, _)| read),
            io_write_bytes: io.map(|(_, write)| write),
        }
    }
}

impl Drop for JobCgroup {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Direct runner jobs use their durable job kind, not the executable they run.
pub(crate) fn admit_runner_job_cpu(
    job_id: &str,
    kind: &str,
    requested: Option<u64>,
    limit: Option<u64>,
) -> io::Result<CpuAdmission> {
    if kind != "runner.exec" {
        return try_admit_cpu(job_id, requested);
    }
    let capacity = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    let limit = limit
        .or(requested)
        .unwrap_or_else(|| default_exec_cpu_limit(capacity));
    let result = (|| {
        let Some(job) = JobCgroup::create_unlimited(job_id)? else {
            return Ok(None);
        };
        // Quota reservations must not see a half-configured exec leaf.
        let lock = fs::File::open(job.dir.parent().expect("job tree"))?;
        lock.lock()?;
        configure_exec_cpu(&job.dir, limit)?;
        Ok::<_, io::Error>(Some(job))
    })();
    match result {
        Ok(Some(job)) => return Ok(CpuAdmission::Granted(job)),
        Ok(None) => crate::host_load::warn_runner_exec_cpu_policy("no delegated job cgroup"),
        Err(error) => crate::host_load::warn_runner_exec_cpu_policy(error),
    }
    // The driver still applies its usual containment and resource guards.
    if requested.is_some() {
        return try_admit_cpu(job_id, requested);
    }
    Ok(CpuAdmission::Unavailable)
}

fn default_exec_cpu_limit(cpus: u64) -> u64 {
    (cpus / 8).max(2)
}

fn configure_exec_cpu(dir: &Path, limit: u64) -> io::Result<()> {
    let quota = limit
        .checked_mul(CPU_PERIOD_USEC)
        .filter(|quota| *quota > 0)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid runner exec CPU limit")
        })?;
    // Do not create substitutes for missing controller files.
    use std::io::Write;
    let mut weight = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("cpu.weight"))?;
    let mut max = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("cpu.max"))?;
    max.write_all(format!("{quota} {CPU_PERIOD_USEC}").as_bytes())?;
    weight.write_all(EXEC_CPU_WEIGHT.to_string().as_bytes())
}

fn is_low_weight_job(dir: &Path) -> bool {
    read_u64(&dir.join("cpu.weight")) == Some(EXEC_CPU_WEIGHT) && quota_cpus(dir).is_some()
}

/// Create an equal-weight cgroup, or atomically reserve a declared CPU grant.
/// Quota files double as reservations, including pre-spawn claims and jobs
/// that outlive a daemon. Only quota admission needs the parent lock.
pub fn try_admit_cpu(job_id: &str, requested: Option<u64>) -> io::Result<CpuAdmission> {
    let Some(jobs) = jobs_dir() else {
        return Ok(CpuAdmission::Unavailable);
    };
    let control = fs::read_to_string(jobs.join("cgroup.subtree_control"))?;
    if !control.split_whitespace().any(|name| name == "cpu") {
        return Ok(CpuAdmission::Unavailable);
    }
    let Some(grant) = requested else {
        let Some(job) = JobCgroup::create_in(jobs, Some(job_id), 0)? else {
            return Ok(CpuAdmission::Unavailable);
        };
        // A new cgroup starts with cpu.max = max: share under contention,
        // without reserving capacity or limiting use of otherwise idle CPUs.
        fs::write(job.dir.join("cpu.weight"), JOB_CPU_WEIGHT)?;
        return Ok(CpuAdmission::Granted(job));
    };
    let capacity = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    if grant == 0 || grant > capacity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cpus must be between 1 and {capacity}, got {grant}"),
        ));
    }
    let lock = fs::File::open(jobs)?;
    lock.lock()?;
    let mut used = 0_u64;
    for entry in fs::read_dir(jobs)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let dir = entry.path();
            if !is_low_weight_job(&dir) {
                used = used.saturating_add(quota_cpus(&dir).unwrap_or(0));
            }
        }
    }
    if used.saturating_add(grant) > capacity {
        return Ok(CpuAdmission::Waiting);
    }
    let Some(job) = JobCgroup::create_in(jobs, Some(job_id), 0)? else {
        return Ok(CpuAdmission::Unavailable);
    };
    fs::write(
        job.dir.join("cpu.max"),
        format!("{} {CPU_PERIOD_USEC}", grant * CPU_PERIOD_USEC),
    )?;
    Ok(CpuAdmission::Granted(job))
}

pub enum CpuAdmission {
    Unavailable,
    Waiting,
    Granted(JobCgroup),
}

use homeboy_engine_primitives::resource_usage::{CpuGrant, CpuMode};

/// Observe status without taking ownership of or stopping the cgroup.
pub fn live_cpu_grant(job_id: uuid::Uuid) -> Option<CpuGrant> {
    let dir = jobs_dir()?.join(job_id.to_string());
    let stat = fs::read_to_string(dir.join("cpu.stat")).ok()?;
    Some(cpu_grant(
        &dir,
        event_count(&stat, "nr_throttled"),
        event_count(&stat, "throttled_usec"),
    ))
}

fn cpu_grant(dir: &Path, nr_throttled: Option<u64>, throttled_usec: Option<u64>) -> CpuGrant {
    let cpus = quota_cpus(dir);
    let mode = if cpus.is_some() {
        Some(CpuMode::Max)
    } else if dir.join("cpu.weight").is_file() {
        Some(CpuMode::Weight)
    } else {
        None
    };
    CpuGrant {
        mode,
        cpus,
        enforced: mode.is_some(),
        nr_throttled,
        throttled_usec,
    }
}

/// CPUs the job this process runs in was granted with `--cpus`.
pub fn own_cpu_grant() -> Option<usize> {
    quota_cpus(&own_cgroup_dir()?).map(|cpus| cpus as usize)
}

fn quota_cpus(dir: &Path) -> Option<u64> {
    let value = fs::read_to_string(dir.join("cpu.max")).ok()?;
    let mut fields = value.split_whitespace();
    let quota = fields.next()?.parse::<u64>().ok()?;
    let period = fields
        .next()?
        .parse::<u64>()
        .ok()
        .filter(|period| *period != 0)?;
    Some(quota.div_ceil(period))
}

fn task_limit(process_count_limit: u64) -> u64 {
    process_count_limit.saturating_mul(TASKS_PER_PROCESS)
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn event_count(events: &str, name: &str) -> Option<u64> {
    events.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next() == Some(name))
            .then(|| fields.next()?.parse().ok())
            .flatten()
    })
}

/// `io.stat` read and write bytes, summed over its per-device lines
/// (`8:0 rbytes=1 wbytes=2 ...`).
pub fn io_bytes(stat: &str) -> (u64, u64) {
    let mut totals = (0_u64, 0_u64);
    for field in stat.split_whitespace() {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let value = value.parse::<u64>().unwrap_or(0);
        match key {
            "rbytes" => totals.0 = totals.0.saturating_add(value),
            "wbytes" => totals.1 = totals.1.saturating_add(value),
            _ => {}
        }
    }
    totals
}

/// Shared harness for end-to-end job cgroup tests in a delegated user scope.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_job_cpu_policy_in_delegated_scope() {
        test_support::run_in_delegated_scope(
            "job_cgroup::tests::delegated_runner_job_cpu_policy",
            &[],
        );
    }

    #[test]
    #[ignore = "inner half of runner_job_cpu_policy_in_delegated_scope"]
    fn delegated_runner_job_cpu_policy() {
        if !test_support::inside_delegated_scope() {
            return;
        }
        let jobs = initialize(0).unwrap();
        let control = fs::read_to_string(jobs.join("cgroup.subtree_control")).unwrap();
        if !control.split_whitespace().any(|name| name == "cpu") {
            eprintln!("skipping CPU policy test: needs CPU delegation");
            return;
        }
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
        for (kind, limit, weight, quota) in [
            (
                "runner.exec",
                None,
                "20",
                Some(default_exec_cpu_limit(cpus)),
            ),
            ("runner.exec", Some(3), "20", Some(3)),
            ("agent-task", None, "100", None),
            ("gate", None, "100", None),
            ("workflow", None, "100", None),
            ("cadence", None, "100", None),
        ] {
            let CpuAdmission::Granted(job) =
                admit_runner_job_cpu("cpu-policy", kind, None, limit).unwrap()
            else {
                panic!("no CPU cgroup for {kind}");
            };
            assert_eq!(
                fs::read_to_string(job.dir.join("cpu.weight"))
                    .unwrap()
                    .trim(),
                weight,
                "{kind}"
            );
            assert_eq!(quota_cpus(&job.dir), quota, "{kind}");
        }
        test_support::assert_job_cgroups_removed(jobs);
    }

    #[test]
    fn runner_exec_cpu_defaults_and_missing_controller_file() {
        for (cpus, limit) in [(1, 2), (8, 2), (24, 3), (32, 4), (63, 7)] {
            assert_eq!(default_exec_cpu_limit(cpus), limit);
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cpu.weight"), "100").unwrap();
        assert!(configure_exec_cpu(dir.path(), 2).is_err());
        assert_eq!(read_u64(&dir.path().join("cpu.weight")), Some(100));
        assert!(!is_low_weight_job(dir.path()));
    }

    const MOUNTINFO: &str =
        "35 24 0:30 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw\n";

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("homeboy-job-cgroup-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fake_service(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("cgroup.controllers"), "cpu io memory pids\n").unwrap();
        fs::write(dir.join("cgroup.procs"), "").unwrap();
    }

    #[test]
    fn sibling_job_tree_unit_resolves_beside_daemon_cgroup() {
        let own = cgroup_dir_from(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/homeboy-daemon.service\n",
            MOUNTINFO,
        )
        .unwrap();
        assert_eq!(
            job_tree_service_dir(&own, "homeboy-daemon-jobs.service").unwrap(),
            Path::new(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/homeboy-daemon-jobs.service"
            )
        );
    }

    #[test]
    fn self_delegated_unit_resolves_to_daemon_unit_cgroup() {
        let own = cgroup_dir_from(
            "0::/wp.slice/wp-coding-agents.slice/homeboy-daemon.service/daemon\n",
            MOUNTINFO,
        )
        .unwrap();
        assert_eq!(
            job_tree_service_dir(&own, "homeboy-daemon.service").unwrap(),
            Path::new("/sys/fs/cgroup/wp.slice/wp-coding-agents.slice/homeboy-daemon.service")
        );
    }

    #[test]
    fn failed_migration_probe_is_err_and_leaves_no_jobs_dir() {
        let root = TempRoot::new();
        let service = root.0.join("homeboy-daemon-jobs.service");
        fake_service(&service);
        let cell = OnceLock::new();
        let result = cell
            .get_or_init(|| {
                delegate_in(&service, 0, |_| {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied).to_string())
                })
            })
            .clone();
        let error = result.unwrap_err();
        assert!(error.contains("cannot migrate processes into"), "{error}");
        assert!(error.contains("permission denied"), "{error}");
        assert!(error.contains("common ancestor"), "{error}");
        assert!(delegated(&cell).is_none());
    }

    #[test]
    fn real_probe_fails_without_a_writable_cgroup_procs() {
        let root = TempRoot::new();
        let service = root.0.join("homeboy-daemon-jobs.service");
        fake_service(&service);
        let cell = OnceLock::new();
        cell.get_or_init(|| delegate_in(&service, 0, probe_migration));
        let error = cell.get().unwrap().clone().unwrap_err();
        assert!(error.contains("cannot migrate processes into"), "{error}");
        assert!(delegated(&cell).is_none());
        // The probe cgroup is removed again.
        let leftovers = fs::read_dir(service.join(JOBS_DIR))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn self_delegated_cleanup_keeps_daemon_leaf_and_only_touches_jobs() {
        let root = TempRoot::new();
        let service = root.0.join("homeboy-daemon.service");
        fake_service(&service);
        let leaf = service.join("daemon");
        fs::create_dir_all(&leaf).unwrap();
        fs::create_dir_all(service.join(JOBS_DIR).join("stale-job")).unwrap();
        let own = leaf.clone();
        let resolved = job_tree_service_dir(&own, "homeboy-daemon.service").unwrap();
        assert_eq!(resolved, service);
        let jobs = delegate_in(&resolved, 1024, |_| Ok(())).unwrap();
        assert_eq!(jobs, service.join(JOBS_DIR));
        assert!(leaf.is_dir(), "daemon leaf must survive startup cleanup");
        assert!(!jobs.join("stale-job").exists());
        assert_eq!(fs::read_to_string(jobs.join("memory.max")).unwrap(), "1024");
    }

    #[test]
    fn job_tree_root_holding_processes_is_refused() {
        let root = TempRoot::new();
        let service = root.0.join("homeboy-daemon.service");
        fake_service(&service);
        fs::write(service.join("cgroup.procs"), "1234\n").unwrap();
        let error = delegate_in(&service, 0, |_| Ok(())).unwrap_err();
        assert!(error.contains("holds processes in its root"), "{error}");
        assert!(!service.join(JOBS_DIR).exists());
    }
}
