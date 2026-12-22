//! Whether a step has ended, and how to stop it.
//!
//! A step is its whole process group, not only the `/bin/sh` wrapper that
//! leads it: the wrapper can be killed while the command it runs lives on
//! (#21003). [`StepProcesses`] is the one owner of that answer. Launch,
//! re-adoption, restart recovery, cancellation and scratch release all ask it.
//!
//! In a job cgroup the wrapper's end does end the step, because the supervisor
//! then stops the cgroup and every descendant in it.
//!
//! The group is named by the wrapper's PID. The kernel does not reuse that PID
//! while the group has members, but once the group is empty the number can
//! name someone else's. A group is therefore only waited on or signalled with
//! proof that it is this step's.

use std::path::Path;
use std::time::{Duration, Instant};

use super::controller_job_driver::{ControllerJobExecutionOwner, ControllerJobExecutionProcess};
use super::step_job::{StepChild, SUPERVISE_POLL};
use crate::error::{Error, Result};
use crate::job_cgroup::JobCgroup;
use crate::process::ProcessIdentityState;

const STOP_DEADLINE: Duration = Duration::from_secs(15);

/// The processes of one spawned step.
pub(super) struct StepProcesses<'a> {
    /// The wrapper, which leads the step's process group.
    pub child: &'a StepChild,
    pub cgroup: Option<&'a JobCgroup>,
    /// The step's own scratch directory. It is the `TMPDIR` the step was
    /// started with, so it also identifies the step's processes.
    pub scratch: Option<&'a Path>,
}

#[derive(Debug, PartialEq, Eq)]
enum StepState {
    /// Still running. Lists the group's members once the wrapper is gone.
    Running(Vec<u32>),
    Ended,
    /// The wrapper is gone and its group ID names processes that cannot be
    /// tied to this step.
    Unattributed,
}

impl StepProcesses<'_> {
    /// Every process of the step is proven gone, so its scratch is unused.
    pub fn ended(&self) -> bool {
        self.state() == StepState::Ended
    }

    /// Nothing is left that a supervisor may wait for.
    pub fn finished(&self) -> bool {
        !matches!(self.state(), StepState::Running(_))
    }

    /// The processes that keep this step's job owned across a daemon restart.
    pub fn execution_owner(&self) -> ControllerJobExecutionOwner {
        let mut processes = vec![ControllerJobExecutionProcess {
            pid: self.child.pid,
            start_identity: self.child.start_identity.clone(),
        }];
        // With delegated cgroups the successor ends leftovers with the cgroup.
        if crate::job_cgroup::jobs_dir().is_none() {
            if let StepState::Running(members) = self.state() {
                processes.extend(members.into_iter().filter_map(|pid| {
                    Some(ControllerJobExecutionProcess {
                        pid,
                        start_identity: crate::process::process_start_identity(pid).ok()??,
                    })
                }));
            }
        }
        ControllerJobExecutionOwner::Processes(processes)
    }

    /// Stop the step: with its own cgroup, `cgroup.kill` reaches every member
    /// whatever its session or process group, then the emptied cgroup is
    /// removed. Without one, stop the wrapper's tree and its process group.
    pub fn stop(&self) -> Result<()> {
        match self.cgroup {
            Some(cgroup) => cgroup.stop().map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("stop step child {} cgroup", self.child.pid)),
                )
            }),
            None => self.stop_processes(),
        }
    }

    fn stop_processes(&self) -> Result<()> {
        let grace = crate::process::PROCESS_TREE_SIGTERM_GRACE;
        if self.wrapper() == ProcessIdentityState::Live {
            crate::process::terminate_process_tree(self.child.pid, grace)?;
        }
        let started = Instant::now();
        let mut terminated = false;
        // Membership is proven again before every signal.
        while let StepState::Running(members) = self.state() {
            if started.elapsed() >= STOP_DEADLINE {
                return Err(Error::internal_unexpected(format!(
                    "step child {} did not stop after cancellation",
                    self.child.pid
                )));
            }
            let signal = if started.elapsed() >= grace {
                Some(crate::process::SIGNAL_KILL)
            } else {
                (!terminated).then_some(crate::process::SIGNAL_TERMINATE)
            };
            if let Some(signal) = signal {
                for pid in &members {
                    crate::process::signal_pid(*pid, signal)?;
                }
                terminated |= !members.is_empty();
            }
            std::thread::sleep(SUPERVISE_POLL);
        }
        Ok(())
    }

    fn state(&self) -> StepState {
        match self.wrapper() {
            // Unreadable evidence never proves an end.
            ProcessIdentityState::Live | ProcessIdentityState::Unverifiable => {
                return StepState::Running(Vec::new())
            }
            // The PID was reused, which the kernel only does for an empty group.
            ProcessIdentityState::IdentityMismatch => return StepState::Ended,
            ProcessIdentityState::Dead if self.cgroup.is_some() => return StepState::Ended,
            ProcessIdentityState::Dead => {}
        }
        // A member that is starting a program or exiting briefly has no
        // readable environment, so a missing proof is looked for again.
        for _ in 0..3 {
            match homeboy_engine_primitives::command::process_group_live_members(self.child.pid) {
                Err(_) => return StepState::Running(Vec::new()),
                Ok(members) if members.is_empty() => return StepState::Ended,
                Ok(members) if self.owns_group(&members) => return StepState::Running(members),
                Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        StepState::Unattributed
    }

    fn wrapper(&self) -> ProcessIdentityState {
        crate::process::process_identity_state_with_start_identity(
            self.child.pid,
            None,
            Some(&self.child.start_identity),
        )
    }

    /// The wrapper still holds its PID as this daemon's unreaped child, or a
    /// member was started with this step's scratch.
    fn owns_group(&self, members: &[u32]) -> bool {
        crate::process::is_unreaped_child(self.child.pid)
            || self.scratch.is_some_and(|scratch| {
                let scratch = scratch.display().to_string();
                members.iter().any(|pid| {
                    crate::process::pid_has_environment_value(*pid, "TMPDIR", &scratch)
                        .unwrap_or(false)
                })
            })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use homeboy_engine_primitives::command::process_is_running;

    /// A group whose leader is gone is this step's only with proof. Without
    /// it the group is neither waited on nor signalled, and scratch is kept.
    #[test]
    fn a_leaderless_group_is_only_touched_with_proof_that_it_is_the_steps() {
        let scratch = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 >/dev/null & echo $!; read _"])
            .env("TMPDIR", scratch.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        crate::process::detach_from_caller_session(&mut command);
        let mut leader = command.spawn().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(leader.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        let member: u32 = line.trim().parse().unwrap();
        let child = StepChild {
            pid: leader.id(),
            start_identity: crate::process::process_start_identity(leader.id())
                .unwrap()
                .unwrap(),
        };
        // Closes stdin, so the leader exits, and reaps it.
        leader.wait().unwrap();

        let step = |scratch| StepProcesses {
            child: &child,
            cgroup: None,
            scratch,
        };
        let foreign = step(Some(Path::new("/another/step")));
        assert_eq!(foreign.state(), StepState::Unattributed);
        assert!(foreign.finished() && !foreign.ended());
        foreign.stop().unwrap();
        assert!(process_is_running(member), "signalled an unproven group");

        let own = step(Some(scratch.path()));
        assert_eq!(own.state(), StepState::Running(vec![member]));
        own.stop().unwrap();
        assert!(own.ended() && !process_is_running(member));
    }
}
