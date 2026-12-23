//! Descendant sweep for contained agent-task children (Extra-Chill/homeboy#20215).
//!
//! Process-group containment owns only the group the provider leads. A
//! descendant that leaves that group (`nohup … &`, `setsid`, a daemonizing
//! tool) escapes every group-scoped terminal path, and Homeboy then finalized
//! the attempt and deleted its workspace while those processes kept running.
//!
//! On Linux hosts with a delegated job cgroup subtree the containment spawns
//! the provider into its own cgroup instead, which no descendant can leave.
//! Everywhere else this sweep runs after the group teardown. Its candidates
//! are processes whose ancestry, observed while the provider ran, leads to the
//! provider, and processes whose cwd is inside the attempt-owned workspace.
//! Candidates get SIGTERM, then SIGKILL after a grace period, and every one is
//! reported so a leak is visible in the attempt's evidence without anyone
//! checking `ps`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

const SWEEP_TERM_GRACE: Duration = Duration::from_secs(2);
const SWEEP_KILL_GRACE: Duration = Duration::from_secs(2);
const SWEEP_POLL: Duration = Duration::from_millis(50);

/// Why a process was treated as part of the contained tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SweepMatch {
    /// A member of the provider's own job cgroup.
    Cgroup,
    /// Its ancestry led to the provider while it ran.
    Ancestry,
    /// Its cwd is inside the attempt-owned workspace.
    WorkspaceCwd,
}

/// One process Homeboy had to terminate after the provider tree's group
/// teardown, or could not terminate at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SweptProcess {
    pub(crate) pid: u32,
    pub(crate) command: String,
    pub(crate) cwd: Option<String>,
    pub(crate) matched_by: SweepMatch,
    /// The last signal Homeboy sent (`SIGTERM`, `SIGKILL`, or `cgroup.kill`).
    pub(crate) signal: &'static str,
    /// `false` when the process was still running after the final signal.
    pub(crate) terminated: bool,
}

/// One row of the host process table, as far as the sweep needs it.
#[derive(Debug, Clone)]
struct ProcessInfo {
    pid: u32,
    parent_pid: u32,
    /// Kernel start identity, so a reused pid is never mistaken for the
    /// process that was observed.
    start: String,
    uid: Option<u32>,
    zombie: bool,
    command: String,
    cwd: Option<PathBuf>,
}

/// Tracks the provider tree's ancestry while it runs and sweeps what survived
/// the group teardown.
#[derive(Default)]
pub(crate) struct DescendantSweep {
    workspace: Option<PathBuf>,
    observed: BTreeMap<u32, String>,
}

impl DescendantSweep {
    /// Treat processes whose cwd is inside `root` as owned by this tree. Only
    /// attempt-owned workspaces qualify: a caller's own checkout can host
    /// unrelated operator processes.
    pub(crate) fn set_workspace(&mut self, root: &Path) {
        self.workspace = Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    }

    /// Record every current descendant of `roots`. Called while the tree runs
    /// and once before teardown, because a descendant orphaned by the
    /// teardown is reparented and loses its ancestry. For the same reason a
    /// root that was already reaped has no descendants left to find, so the
    /// process table is not read for it.
    pub(crate) fn observe(&mut self, roots: &[u32]) {
        let roots: Vec<u32> = roots
            .iter()
            .copied()
            .filter(|root| *root > 1 && !is_reaped(*root))
            .collect();
        if roots.is_empty() {
            return;
        }
        let table = snapshot(false);
        let parents = table
            .iter()
            .map(|process| (process.pid, process.parent_pid));
        let parents: Vec<_> = parents.collect();
        for root in roots {
            for (pid, _) in
                homeboy_engine_primitives::process_table::descendants(root, parents.iter().copied())
            {
                if let Some(process) = table.iter().find(|process| process.pid == pid) {
                    self.observed.insert(pid, process.start.clone());
                }
            }
        }
    }

    /// Terminate every remaining candidate and report each one. Candidates
    /// come only from recorded ancestry or a workspace cwd, so without either
    /// the process table is not read.
    pub(crate) fn sweep(&mut self) -> Vec<SweptProcess> {
        if self.observed.is_empty() && self.workspace.is_none() {
            return Vec::new();
        }
        let table = snapshot(self.workspace.is_some());
        let candidates = self.candidates(&table);
        if candidates.is_empty() {
            return Vec::new();
        }
        terminate(candidates)
    }

    fn candidates(&self, table: &[ProcessInfo]) -> Vec<(ProcessInfo, SweepMatch)> {
        let own_pid = std::process::id();
        let parents: Vec<_> = table
            .iter()
            .map(|process| (process.pid, process.parent_pid))
            .collect();
        let mut protected: HashSet<u32> =
            homeboy_engine_primitives::process_table::ancestors(own_pid, parents.iter().copied())
                .into_iter()
                .collect();
        protected.insert(own_pid);
        let own_uid = current_uid();

        let mut matched: BTreeMap<u32, SweepMatch> = BTreeMap::new();
        for process in table {
            if process.pid <= 1 || process.zombie || protected.contains(&process.pid) {
                continue;
            }
            if own_uid.is_some() && process.uid.is_some() && process.uid != own_uid {
                continue;
            }
            if self.observed.get(&process.pid) == Some(&process.start) {
                matched.insert(process.pid, SweepMatch::Ancestry);
            } else if let (Some(workspace), Some(cwd)) = (&self.workspace, &process.cwd) {
                if cwd.starts_with(workspace) {
                    matched.insert(process.pid, SweepMatch::WorkspaceCwd);
                }
            }
        }
        // A live candidate's own descendants belong to the tree too, even when
        // they were forked after the last observation.
        let roots: Vec<u32> = matched.keys().copied().collect();
        for root in roots {
            for (pid, _) in
                homeboy_engine_primitives::process_table::descendants(root, parents.iter().copied())
            {
                if !protected.contains(&pid) {
                    matched.entry(pid).or_insert(SweepMatch::Ancestry);
                }
            }
        }
        matched
            .into_iter()
            .filter_map(|(pid, matched_by)| {
                let process = table.iter().find(|process| process.pid == pid)?;
                (!process.zombie).then(|| (process.clone(), matched_by))
            })
            .collect()
    }
}

/// SIGTERM every candidate, SIGKILL whatever ignores it, and report both.
fn terminate(candidates: Vec<(ProcessInfo, SweepMatch)>) -> Vec<SweptProcess> {
    let mut swept: Vec<SweptProcess> = candidates
        .iter()
        .map(|(process, matched_by)| SweptProcess {
            pid: process.pid,
            command: process.command.clone(),
            cwd: process.cwd.as_ref().map(|cwd| cwd.display().to_string()),
            matched_by: *matched_by,
            signal: "SIGTERM",
            terminated: false,
        })
        .collect();
    let identities: Vec<(u32, String)> = candidates
        .iter()
        .map(|(process, _)| (process.pid, process.start.clone()))
        .collect();

    for (pid, _) in &identities {
        signal(*pid, Signal::Term);
    }
    let mut alive = wait_for_exit(&identities, SWEEP_TERM_GRACE);
    if !alive.is_empty() {
        for pid in &alive {
            signal(*pid, Signal::Kill);
        }
        for process in swept.iter_mut().filter(|p| alive.contains(&p.pid)) {
            process.signal = "SIGKILL";
        }
        let remaining: Vec<_> = identities
            .iter()
            .filter(|(pid, _)| alive.contains(pid))
            .cloned()
            .collect();
        alive = wait_for_exit(&remaining, SWEEP_KILL_GRACE);
    }
    for process in &mut swept {
        process.terminated = !alive.contains(&process.pid);
    }
    swept
}

/// Poll until every identity is gone or `grace` passes; returns survivors.
fn wait_for_exit(identities: &[(u32, String)], grace: Duration) -> HashSet<u32> {
    let deadline = Instant::now() + grace;
    loop {
        let live = live_identities();
        let alive: HashSet<u32> = identities
            .iter()
            .filter(|(pid, start)| live.get(pid) == Some(start))
            .map(|(pid, _)| *pid)
            .collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(SWEEP_POLL);
    }
}

/// Live, non-zombie processes keyed by pid with their start identity.
fn live_identities() -> HashMap<u32, String> {
    snapshot(false)
        .into_iter()
        .filter(|process| !process.zombie)
        .map(|process| (process.pid, process.start))
        .collect()
}

/// One reading of the process table, asked whether anything uses a directory.
pub(crate) struct ProcessTable(Vec<ProcessInfo>);

impl ProcessTable {
    pub(crate) fn read() -> Self {
        Self(snapshot(true))
    }

    /// The live process using `root`: its cwd is inside, or its command line
    /// names it. `Err` when the table could not be read, because then nothing
    /// proves `root` is unused.
    pub(crate) fn using(&self, root: &Path) -> Result<Option<u32>, &'static str> {
        if !self
            .0
            .iter()
            .any(|process| process.pid == std::process::id())
        {
            return Err("the process table could not be read");
        }
        let name = root.to_string_lossy();
        Ok(self
            .0
            .iter()
            .find(|process| {
                !process.zombie
                    && (process.command.contains(name.as_ref())
                        || process
                            .cwd
                            .as_ref()
                            .is_some_and(|cwd| cwd.starts_with(root)))
            })
            .map(|process| process.pid))
    }
}

enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal(pid: u32, signal: Signal) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: plain kill(2); the caller verified the start identity, and a
    // vanished pid only yields ESRCH.
    unsafe {
        libc::kill(pid, signal);
    }
}

#[cfg(not(unix))]
fn signal(_pid: u32, _signal: Signal) {}

/// Whether no process, not even a zombie, holds `pid`.
#[cfg(unix)]
fn is_reaped(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: signal 0 only checks that the pid exists.
    let missing = unsafe { libc::kill(pid, 0) } == -1;
    missing && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_reaped(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // SAFETY: getuid(2) cannot fail.
    Some(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn snapshot(with_cwd: bool) -> Vec<ProcessInfo> {
    use std::os::unix::fs::MetadataExt;

    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let dir = entry.path();
            let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
            let after_command = stat.rsplit_once(") ")?.1;
            let fields: Vec<&str> = after_command.split_whitespace().collect();
            let zombie = fields.first()?.starts_with('Z');
            let parent_pid = fields.get(1)?.parse().ok()?;
            let start = fields.get(19)?.to_string();
            let uid = std::fs::metadata(&dir).ok().map(|meta| meta.uid());
            let command = std::fs::read(dir.join("cmdline"))
                .ok()
                .map(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .split('\0')
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|command| !command.is_empty())
                .or_else(|| {
                    std::fs::read_to_string(dir.join("comm"))
                        .ok()
                        .map(|comm| comm.trim().to_string())
                })
                .unwrap_or_default();
            let cwd = with_cwd
                .then(|| std::fs::read_link(dir.join("cwd")).ok())
                .flatten()
                .map(strip_deleted);
            Some(ProcessInfo {
                pid,
                parent_pid,
                start,
                uid,
                zombie,
                command,
                cwd,
            })
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn snapshot(with_cwd: bool) -> Vec<ProcessInfo> {
    let rows = homeboy_engine_primitives::process_table::snapshot(false).unwrap_or_default();
    let cwds = if with_cwd {
        lsof_cwds()
    } else {
        HashMap::new()
    };
    rows.into_iter()
        .map(|row| ProcessInfo {
            pid: row.pid,
            parent_pid: row.parent_pid,
            start: row.start,
            uid: Some(row.uid),
            zombie: row
                .state
                .as_deref()
                .is_some_and(|state| state.starts_with('Z')),
            command: if row.command.is_empty() {
                row.executable
            } else {
                row.command
            },
            cwd: cwds.get(&row.pid).cloned(),
        })
        .collect()
}

/// Every visible process's cwd, from one `lsof` pass.
#[cfg(all(unix, not(target_os = "linux")))]
fn lsof_cwds() -> HashMap<u32, PathBuf> {
    let Ok(output) = std::process::Command::new("lsof")
        .args(["-nP", "-a", "-d", "cwd", "-Fpn"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return HashMap::new();
    };
    parse_lsof_cwds(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(test, all(unix, not(target_os = "linux"))))]
fn parse_lsof_cwds(output: &str) -> HashMap<u32, PathBuf> {
    let mut cwds = HashMap::new();
    let mut pid = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse::<u32>().ok();
        } else if let (Some(value), Some(pid)) = (line.strip_prefix('n'), pid) {
            cwds.insert(pid, strip_deleted(PathBuf::from(value)));
        }
    }
    cwds
}

#[cfg(not(unix))]
fn snapshot(_with_cwd: bool) -> Vec<ProcessInfo> {
    Vec::new()
}

/// Linux reports the cwd of a removed directory as `<path> (deleted)`.
fn strip_deleted(path: PathBuf) -> PathBuf {
    match path
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
    {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn lsof_field_output_maps_each_pid_to_its_cwd() {
        let cwds = parse_lsof_cwds("p12\nfcwd\nn/tmp/work\np40\nfcwd\nn/var/a b\n");
        assert_eq!(cwds.get(&12), Some(&PathBuf::from("/tmp/work")));
        assert_eq!(cwds.get(&40), Some(&PathBuf::from("/var/a b")));
    }
}
