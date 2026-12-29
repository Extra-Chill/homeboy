//! Process-tree containment for agent-task provider and gate command spawns.
//!
//! A provider agent is not a leaf process. It spawns its own tooling — build
//! systems, test runners, linkers — and those grandchildren are what actually
//! consume the host. Spawning a provider as a plain [`Command`] child leaves
//! every one of those descendants unowned: `Child::kill` signals the direct
//! child only, and a controller that dies (cancel, operator kill, OOM) reaps
//! nothing at all. Extra-Chill/homeboy#11477 observed the full chain surviving
//! a run Homeboy had already marked terminal: cook → provider → build driver →
//! three compiler processes at 90-95% CPU, and later an orphaned linked test
//! binary four minutes past termination. Every level had to be killed by hand,
//! by pid.
//!
//! This module is the single place the agent-task execution paths obtain
//! containment, so provider execution, provider readiness probes, and
//! repo-local gate execution all terminalize the same way:
//!
//! * the child leads its own process group, so termination signals the whole
//!   group instead of one pid;
//! * a controller death guard (a `fork()`ed watcher holding the read end of a
//!   pipe this process owns) SIGKILLs that group if this process exits for any
//!   reason, including an untrappable SIGKILL;
//! * [`AgentTaskProcessSupervisor`] owns the direct child, so every exit path —
//!   timeout, liveness kill, clean exit, early `return`, and unwind — terminates
//!   the group and waits the leader.
//!
//! Reaping is deliberately unconditional rather than "only on failure". The
//! orphaned test binary in #11477 outlived a provider that had already exited,
//! so a clean provider exit is exactly the case that leaked.
//!
//! The forked controller-death guard closes every inherited descriptor except
//! its own liveness pipe, so overlapping containments do not keep each other's
//! guards alive.
//!
//! A descendant can still leave the group (`nohup … &`, `setsid`, a
//! daemonizing tool). On Linux hosts with a delegated job cgroup subtree the
//! workload root also joins its own [`JobCgroup`], which no descendant can
//! leave, and teardown ends with `cgroup.kill`. Without one, teardown ends with
//! a [`DescendantSweep`]. Either way every process that had to be killed after
//! the group teardown, or survived it, is reported through
//! [`AgentTaskProcessContainment::swept_processes`] (#20215).

use std::ops::{Deref, DerefMut};
use std::process::{Child, Command};

use homeboy_core::engine::command::{
    ExecutionCleanup, ExecutionIdentity, ExecutionOwner, ExecutionOwnerPrep,
};
use homeboy_core::job_cgroup::JobCgroup;
use homeboy_core::lab_capacity::{cpu_share::CpuShare, pin_command};

use crate::agent_task_process_sweep::{DescendantSweep, SweepMatch, SweptProcess};

/// Owns the process group of one spawned agent-task child.
///
/// Construct with [`AgentTaskProcessContainment::prepare`] *before* spawning
/// (the process-group isolation is installed on the [`Command`]) and call
/// [`AgentTaskProcessContainment::attach`] immediately after spawning.
pub(crate) struct AgentTaskProcessContainment {
    prep: Option<ExecutionOwnerPrep>,
    owner: Option<ExecutionOwner>,
    identity: Option<ExecutionIdentity>,
    reaped: bool,
    cgroup: Option<JobCgroup>,
    usage: Option<homeboy_engine_primitives::resource_usage::ResourceUsage>,
    sweep: DescendantSweep,
    swept: Vec<SweptProcess>,
    swept_done: bool,
    /// The CPUs an agent's tree is pinned to, held while it runs.
    _cpu_share: Option<CpuShare>,
}

impl AgentTaskProcessContainment {
    /// [`Self::prepare`] for a command that runs an agent: its tree is also
    /// pinned to one CPU share, so the tools it starts size themselves to that
    /// instead of the whole host (#21172).
    pub(crate) fn prepare_agent(command: &mut Command) -> std::io::Result<Self> {
        let share = CpuShare::acquire();
        if let Some(share) = &share {
            pin_command(command, share.cpus());
        }
        let mut containment = Self::prepare(command)?;
        containment._cpu_share = share;
        Ok(containment)
    }

    /// Install process-group isolation and the controller death guard on
    /// `command`. Must be called before `command.spawn()`.
    pub(crate) fn prepare(command: &mut Command) -> std::io::Result<Self> {
        let prep = ExecutionOwner::prepare(command)?;
        // Registered after the owner's isolation, so only the workload root
        // (and every descendant it forks) joins: the Linux execution
        // supervisor stays outside and survives `cgroup.kill` to report.
        // Without delegation this is `None` and teardown sweeps instead.
        let cgroup = JobCgroup::create_unlimited(&format!("agent-task-{}", uuid::Uuid::new_v4()))
            .ok()
            .flatten();
        if let Some(cgroup) = cgroup.as_ref() {
            cgroup.join_before_exec(command);
        }
        Ok(Self {
            prep: Some(prep),
            owner: None,
            identity: None,
            reaped: false,
            cgroup,
            usage: None,
            sweep: DescendantSweep::default(),
            swept: Vec::new(),
            swept_done: false,
            _cpu_share: None,
        })
    }

    /// Treat processes whose cwd is inside `root` as part of this tree when
    /// no job cgroup contains it. Only for attempt-owned workspaces, which
    /// Homeboy removes once the attempt is terminal.
    pub(crate) fn sweep_workspace(&mut self, root: &std::path::Path) {
        self.sweep.set_workspace(root);
    }

    /// Record the tree's current ancestry so a descendant that is later
    /// reparented is still recognized at teardown.
    pub(crate) fn observe_descendants(&mut self) {
        if self.cgroup.is_some() {
            return;
        }
        if let Some(identity) = self.identity {
            self.sweep.observe(&[identity.wait_pid, identity.root_pid]);
        }
    }

    /// Processes Homeboy had to kill after the group teardown, or could not.
    pub(crate) fn swept_processes(&self) -> &[SweptProcess] {
        &self.swept
    }

    /// Start the death guard for `child`. Called after spawn so the guard
    /// cannot inherit the standard library's private spawn error pipe.
    pub(crate) fn attach(&mut self, child: Child) -> std::io::Result<&mut ExecutionOwner> {
        let prep = self
            .prep
            .take()
            .ok_or_else(|| std::io::Error::other("process containment already attached"))?;
        let owner = prep.attach(child)?;
        self.identity = Some(owner.identity());
        self.owner = Some(owner);
        Ok(self.owner.as_mut().expect("attached owner"))
    }

    /// Transfer the spawned child into an unwind-safe supervisor and attach the
    /// controller death guard. An attach failure still drops the supervisor,
    /// which terminates the group and waits the child before returning.
    pub(crate) fn supervise(mut self, child: Child) -> std::io::Result<AgentTaskProcessSupervisor> {
        self.attach(child)?;
        Ok(AgentTaskProcessSupervisor {
            containment: self,
            cleanup_complete: false,
        })
    }

    /// The pid of the contained workload group leader, once attached.
    pub(crate) fn leader_pid(&self) -> Option<u32> {
        self.identity
            .map(|identity| identity.recovery_process_group())
    }

    pub(crate) fn owner_mut(&mut self) -> Option<&mut ExecutionOwner> {
        self.owner.as_mut()
    }

    /// Terminate the contained tree while its leader is still running, then
    /// reap the leader. Used by Homeboy-initiated kills (per-attempt timeout,
    /// liveness watchdog, execution deadline).
    ///
    /// This replaces `Child::kill`, which signals only the direct child and
    /// leaves its build/test descendants running.
    pub(crate) fn terminate_live(&mut self) -> Result<(), String> {
        if self.owner.is_none() {
            return Err("process containment was not attached to a child".to_string());
        }
        self.observe_descendants();
        let owner = self.owner.as_mut().expect("attached owner");
        let result = match owner.drain_and_reap() {
            Ok(outcome) => {
                self.reaped = outcome.cleanup == ExecutionCleanup::Complete;
                outcome.into_root_status().map(|_| ()).map_err(|error| {
                    format!(
                        "could not terminate the contained provider process group{}: {error}",
                        self.leader_suffix()
                    )
                })
            }
            Err(primary_error) => Err(format!(
                "could not terminate the contained provider process group{}: {primary_error}",
                self.leader_suffix()
            )),
        };
        let swept = self.sweep_remaining();
        result.and(swept)
    }

    /// Kill whatever of the tree outlived the group teardown: `cgroup.kill`
    /// when the root joined a job cgroup, the descendant sweep otherwise.
    /// Runs once; an error names processes that are still running.
    fn sweep_remaining(&mut self) -> Result<(), String> {
        if self.swept_done {
            return Ok(());
        }
        self.swept_done = true;
        self.swept = match self.cgroup.take() {
            Some(cgroup) => {
                self.usage = cgroup.counters().usage(0);
                sweep_cgroup(&cgroup)
            }
            None => self.sweep.sweep(),
        };
        let survivors: Vec<String> = self
            .swept
            .iter()
            .filter(|process| !process.terminated)
            .map(|process| format!("{} {}", process.pid, process.command))
            .collect();
        if survivors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "descendants of the contained provider{} survived {}: {}",
                self.leader_suffix(),
                self.swept
                    .iter()
                    .find(|process| !process.terminated)
                    .map(|process| process.signal)
                    .unwrap_or("SIGKILL"),
                survivors.join(", ")
            ))
        }
    }

    /// Reap whatever is still alive in the group after its leader exited on its
    /// own. Idempotent, and a no-op once the tree has already been terminated.
    ///
    /// Call this before joining output-capture readers: a background descendant
    /// still holding an inherited stdout/stderr pipe keeps those readers from
    /// ever seeing EOF.
    pub(crate) fn reap_after_exit(&mut self) -> Result<(), String> {
        if self.reaped {
            return Ok(());
        }
        if self.owner.is_none() {
            self.reaped = true;
            return Ok(());
        }
        self.observe_descendants();
        let owner = self.owner.as_mut().expect("attached owner");
        let result = match owner.try_wait_outcome() {
            Ok(Some(outcome)) => {
                self.reaped = outcome.cleanup == ExecutionCleanup::Complete;
                outcome.into_root_status().map(|_| ()).map_err(|error| {
                    format!(
                        "contained provider process group{} outlived its leader and did not exit: {error}",
                        self.leader_suffix()
                    )
                })
            }
            Ok(None) => return self.terminate_live(),
            Err(error) => Err(format!(
                "contained provider process group{} outlived its leader and did not exit: {error}",
                self.leader_suffix()
            )),
        };
        let swept = self.sweep_remaining();
        result.and(swept)
    }

    fn leader_suffix(&self) -> String {
        self.leader_pid()
            .map(|pid| format!(" (leader pid {pid})"))
            .unwrap_or_default()
    }
}

/// Snapshot the job cgroup's members, `cgroup.kill` them, and wait until the
/// cgroup is empty. Members cannot have left the cgroup by changing session or
/// process group, so this is the whole remaining tree.
fn sweep_cgroup(cgroup: &JobCgroup) -> Vec<SweptProcess> {
    let mut swept: Vec<SweptProcess> = cgroup
        .members()
        .into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .map(|pid| SweptProcess {
            pid,
            command: process_command(pid),
            cwd: process_cwd(pid),
            matched_by: SweepMatch::Cgroup,
            signal: "cgroup.kill",
            terminated: true,
        })
        .collect();
    if cgroup.stop().is_err() {
        let remaining = cgroup.members();
        for process in &mut swept {
            process.terminated = !remaining.contains(&(process.pid as i32));
        }
    }
    swept
}

fn process_command(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split('\0')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn process_cwd(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|cwd| cwd.display().to_string())
}

impl Drop for AgentTaskProcessContainment {
    fn drop(&mut self) {
        // Keep raw containment users from leaking descendants. Only the
        // child-owning supervisor can additionally guarantee waiting the
        // direct child on an early return or unwind.
        let _ = self.reap_after_exit();
    }
}

/// Owns a contained direct child for the full post-spawn lifetime.
///
/// Normal paths explicitly clean up before joining pipe workers. If control
/// instead returns early or unwinds, `Drop` terminates the process group and
/// waits the direct child, without attempting to drain descendant-held pipes.
pub(crate) struct AgentTaskProcessSupervisor {
    containment: AgentTaskProcessContainment,
    cleanup_complete: bool,
}

impl AgentTaskProcessSupervisor {
    pub(crate) fn take_usage(
        &mut self,
    ) -> Option<homeboy_engine_primitives::resource_usage::ResourceUsage> {
        self.containment.usage.take()
    }

    pub(crate) fn leader_pid(&self) -> Option<u32> {
        self.containment.leader_pid()
    }

    pub(crate) fn identity(&self) -> Option<ExecutionIdentity> {
        self.containment.identity
    }

    pub(crate) fn observe_descendants(&mut self) {
        self.containment.observe_descendants();
    }

    pub(crate) fn swept_processes(&self) -> &[SweptProcess] {
        self.containment.swept_processes()
    }

    pub(crate) fn terminate_live(&mut self) -> Result<(), String> {
        let result = self.containment.terminate_live();
        if result.is_ok() {
            self.cleanup_complete = true;
        }
        result
    }

    pub(crate) fn reap_after_exit(&mut self) -> Result<(), String> {
        let result = self.containment.reap_after_exit();
        self.cleanup_complete = result.is_ok();
        result
    }
}

impl Deref for AgentTaskProcessSupervisor {
    type Target = ExecutionOwner;

    fn deref(&self) -> &Self::Target {
        self.containment.owner.as_ref().expect("supervised owner")
    }
}

impl DerefMut for AgentTaskProcessSupervisor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.containment.owner.as_mut().expect("supervised owner")
    }
}

impl Drop for AgentTaskProcessSupervisor {
    fn drop(&mut self) {
        if !self.cleanup_complete {
            let _ = self.containment.terminate_live();
        }
    }
}

/// Render an operator-facing recovery hint for a process group Homeboy could
/// not confirm dead. Keyed on the recorded leader pid so nobody has to go
/// hunting through `ps` output for orphaned build processes.
pub(crate) fn contained_group_recovery_commands(leader_pid: Option<u32>) -> Vec<String> {
    let Some(leader_pid) = leader_pid else {
        return Vec::new();
    };
    vec![
        format!("ps -eo pid=,pgid=,etime=,command= | awk '$2 == {leader_pid}'"),
        format!("kill -TERM -{leader_pid}"),
        format!("kill -KILL -{leader_pid}  # if it ignores SIGTERM"),
    ]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// Poll rather than sleep a fixed interval: `kill(2)` only queues the
    /// signal, so a just-signalled pid can still read as running.
    fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !homeboy_engine_primitives::command::process_is_running(pid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Spawn a contained shell that leaves one background descendant behind and
    /// exits immediately, returning `(child, descendant_pid)`.
    fn spawn_leaking_child(script: &str) -> (AgentTaskProcessContainment, u32) {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut containment =
            AgentTaskProcessContainment::prepare(&mut command).expect("prepare containment");
        let child = command.spawn().expect("spawn contained child");
        let owner = containment.attach(child).expect("attach death guard");

        // Read one line rather than to EOF: the background descendant holds the
        // inherited stdout pipe open, which is precisely the hang this
        // containment exists to prevent.
        let stdout = owner.take_stdout().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read descendant pid");
        let descendant_pid: u32 = line.trim().parse().expect("descendant pid");

        (containment, descendant_pid)
    }

    /// #21172: an agent on a 32-CPU Lab saw every CPU and its test runner
    /// started 64 workers. A declared weight widens the share.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_agents_tools_see_its_cpu_share_not_the_whole_host() {
        use homeboy_core::lab_capacity::{allowed_cpus, cpu_share, LAB_GATE_CPU_WEIGHT_ENV};
        homeboy_core::test_support::with_isolated_home(|_| {
            let visible = || {
                let mut command = Command::new("sh");
                command
                    .args(["-c", "nproc"])
                    .env_remove("OMP_NUM_THREADS")
                    .env_remove("OMP_THREAD_LIMIT")
                    .stdout(Stdio::piped());
                let mut containment = AgentTaskProcessContainment::prepare_agent(&mut command)
                    .expect("prepare containment");
                let child = command.spawn().expect("spawn agent");
                let stdout = containment.attach(child).expect("attach").take_stdout();
                let mut line = String::new();
                BufReader::new(stdout.expect("piped stdout"))
                    .read_line(&mut line)
                    .expect("read nproc");
                line.trim().parse::<usize>().expect("CPU count")
            };
            let allowed = allowed_cpus().len();
            let share = homeboy_core::job_cgroup::own_cpu_grant().unwrap_or_else(|| {
                cpu_share::default_cpu_share(homeboy_core::host_load::host_cpu_count())
            });
            std::env::remove_var(LAB_GATE_CPU_WEIGHT_ENV);
            assert_eq!(visible(), share.min(allowed));
            std::env::set_var(LAB_GATE_CPU_WEIGHT_ENV, (share + 1).to_string());
            assert_eq!(visible(), (share + 1).min(allowed));
            std::env::remove_var(LAB_GATE_CPU_WEIGHT_ENV);
        });
    }

    /// The #11477 regression: the provider exits cleanly and its build/test
    /// descendant keeps running. A clean leader exit must still reap the group.
    #[test]
    fn reaping_after_leader_exit_kills_a_surviving_descendant() {
        let (mut containment, descendant_pid) = spawn_leaking_child("sleep 30 & echo $!; exit 0");

        let owner = containment.owner_mut().expect("attached owner");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if owner.try_wait().expect("leader wait").is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "leader did not exit on its own");
            std::thread::sleep(Duration::from_millis(25));
        }
        // Observing the leader's exit drains its group on every platform: the
        // Linux execution supervisor drains descendants before it exits, and
        // elsewhere the owner terminates the remaining process group once it
        // reaps the root. The non-Linux branch that expected the descendant to
        // outlive the leader predated that drain and failed on macOS (#14832).
        assert!(
            wait_until_gone(descendant_pid, Duration::from_secs(5)),
            "descendant {descendant_pid} survived its leader's observed exit"
        );
        containment
            .reap_after_exit()
            .expect("reaping an already drained group succeeds");
    }

    /// #20215: a process that left the provider's process group keeps running
    /// in the attempt workspace after the provider exits. Teardown must kill it
    /// and report it, ignoring a SIGTERM trap, while leaving processes
    /// elsewhere alone.
    #[test]
    fn teardown_sweeps_and_reports_escaped_processes_in_the_attempt_workspace() {
        let workspace = tempfile::tempdir().expect("workspace");
        let elsewhere = tempfile::tempdir().expect("elsewhere");
        // Started outside the contained tree, as a daemonized escapee is by
        // the time teardown runs: no ancestry, no shared process group.
        let mut escaped = Command::new("sh")
            .args(["-c", "trap '' TERM; while :; do sleep 1; done"])
            .current_dir(workspace.path())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn escaped process");
        let mut unrelated = Command::new("sleep")
            .arg("30")
            .current_dir(elsewhere.path())
            .spawn()
            .expect("spawn unrelated process");

        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]).stdin(Stdio::null());
        let mut containment =
            AgentTaskProcessContainment::prepare(&mut command).expect("prepare containment");
        containment.sweep_workspace(workspace.path());
        let child = command.spawn().expect("spawn contained child");
        let mut supervisor = containment.supervise(child).expect("supervise child");
        let deadline = Instant::now() + Duration::from_secs(5);
        while supervisor.try_wait().expect("leader wait").is_none() {
            assert!(Instant::now() < deadline, "leader did not exit on its own");
            std::thread::sleep(Duration::from_millis(25));
        }
        supervisor
            .reap_after_exit()
            .expect("swept processes were terminated");
        let _ = escaped.wait();

        let swept = supervisor.swept_processes();
        let entry = swept
            .iter()
            .find(|process| process.pid == escaped.id())
            .unwrap_or_else(|| panic!("escaped process was not swept: {swept:?}"));
        assert_eq!(entry.matched_by, SweepMatch::WorkspaceCwd);
        assert_eq!(entry.signal, "SIGKILL", "the TERM trap forces a KILL");
        assert!(entry.terminated);
        assert!(entry.command.contains("trap"), "{entry:?}");
        assert!(!swept.iter().any(|process| process.pid == unrelated.id()));
        assert!(unrelated.try_wait().expect("unrelated status").is_none());
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    /// A Homeboy-initiated kill (timeout / liveness watchdog) must take the
    /// whole tree, not just the direct child.
    #[test]
    fn terminating_a_live_leader_kills_its_descendants() {
        let (mut containment, descendant_pid) =
            spawn_leaking_child("trap '' TERM; sleep 30 & echo $!; wait");
        let leader_pid = containment.leader_pid().expect("leader");

        containment
            .terminate_live()
            .expect("contained tree terminates");

        assert!(
            wait_until_gone(descendant_pid, Duration::from_secs(5)),
            "descendant {descendant_pid} survived termination of leader {leader_pid}"
        );
        assert!(
            wait_until_gone(leader_pid, Duration::from_secs(5)),
            "leader {leader_pid} survived termination"
        );
    }

    /// Forced unwind after spawn must terminate descendants and reap the direct
    /// child, even though no explicit cleanup path runs.
    #[test]
    fn forced_unwind_terminates_group_and_reaps_direct_child() {
        let mut leader_pid = 0;
        let mut descendant_pid = 0;
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut command = Command::new("sh");
            command
                .args(["-c", "sleep 30 & echo $!; sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let containment =
                AgentTaskProcessContainment::prepare(&mut command).expect("prepare containment");
            let child = command.spawn().expect("spawn contained child");
            let mut supervisor = containment.supervise(child).expect("supervise child");
            let stdout = supervisor.take_stdout().expect("piped stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read descendant pid");
            leader_pid = supervisor.identity().expect("identity").wait_pid;
            descendant_pid = line.trim().parse().expect("descendant pid");
            let _supervisor = supervisor;
            panic!("force post-spawn unwind");
        }));

        assert!(unwind.is_err());

        assert!(
            wait_until_gone(descendant_pid, Duration::from_secs(5)),
            "descendant {descendant_pid} survived unwind cleanup"
        );
        assert!(
            wait_until_gone(leader_pid, Duration::from_secs(5)),
            "leader {leader_pid} survived unwind cleanup"
        );
        let wait_result = unsafe {
            libc::waitpid(
                leader_pid as libc::pid_t,
                std::ptr::null_mut(),
                libc::WNOHANG,
            )
        };
        assert_eq!(wait_result, -1, "leader {leader_pid} remained waitable");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD),
            "leader {leader_pid} was not reaped by the supervisor"
        );
    }
}
