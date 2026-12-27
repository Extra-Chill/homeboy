//! Read-only inventory of live daemons with the same SQLite store open.

use serde::{Deserialize, Serialize};

/// The unit that holds runner jobs' cgroups. It never serves a daemon itself:
/// a daemon inside it was started by a job and no service manager owns it.
pub const JOB_TREE_UNIT: &str = "homeboy-runner-jobs.service";

#[derive(Debug, Deserialize, Serialize)]
pub struct StorePeer {
    pub pid: u32,
    pub service: Option<String>,
    /// State directories whose owner lock file this daemon has open. Empty
    /// means the inventory cannot tell which scope it serves.
    #[serde(skip)]
    pub(super) state_dirs: Vec<std::path::PathBuf>,
}

pub fn store_peers() -> Vec<StorePeer> {
    crate::paths::observation_db()
        .map(|path| peers_at(&path))
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Whether another live daemon on this store serves `state_dir`, or might. An
/// unavailable inventory, or a peer whose scope it cannot name, proves nothing
/// and so counts as serving.
pub(super) fn peer_may_serve(state_dir: &std::path::Path) -> bool {
    let peers = crate::paths::observation_db()
        .ok()
        .and_then(|path| peers_at(&path));
    may_serve(peers.as_deref(), std::process::id(), state_dir)
}

fn may_serve(peers: Option<&[StorePeer]>, own_pid: u32, state_dir: &std::path::Path) -> bool {
    // Open descriptors name the resolved path; a scope is recorded as given.
    let Ok(state_dir) = std::fs::canonicalize(state_dir) else {
        return true;
    };
    peers.is_none_or(|peers| {
        peers
            .iter()
            .filter(|peer| peer.pid != own_pid)
            .any(|peer| peer.state_dirs.is_empty() || peer.state_dirs.contains(&state_dir))
    })
}

#[cfg(not(target_os = "linux"))]
fn peers_at(_: &std::path::Path) -> Option<Vec<StorePeer>> {
    None
}

#[cfg(target_os = "linux")]
fn peers_at(path: &std::path::Path) -> Option<Vec<StorePeer>> {
    peers_in(path, std::path::Path::new("/proc"))
}

#[cfg(target_os = "linux")]
fn peers_in(path: &std::path::Path, procfs: &std::path::Path) -> Option<Vec<StorePeer>> {
    use std::os::unix::fs::MetadataExt;

    let store = std::fs::metadata(path).ok()?;
    let procfs = std::fs::read_dir(procfs).ok()?;
    let mut peers: Vec<_> = procfs
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let process = entry.path();
            let argv = std::fs::read(process.join("cmdline")).ok()?;
            if !is_daemon(&argv) {
                return None;
            }
            let descriptors: Vec<_> = std::fs::read_dir(process.join("fd"))
                .ok()?
                .flatten()
                .map(|fd| fd.path())
                .collect();
            if !descriptors.iter().any(|fd| {
                std::fs::metadata(fd)
                    .is_ok_and(|file| file.dev() == store.dev() && file.ino() == store.ino())
            }) {
                return None;
            }
            let mut state_dirs: Vec<_> = descriptors
                .iter()
                .filter_map(|fd| owner_lock_dir(&std::fs::read_link(fd).ok()?))
                .collect();
            state_dirs.sort();
            state_dirs.dedup();
            let service = std::fs::read_to_string(process.join("cgroup"))
                .ok()
                .and_then(|text| service_unit(&text).map(str::to_owned));
            Some(StorePeer {
                pid,
                service,
                state_dirs,
            })
        })
        .collect();
    peers.sort_by_key(|peer| peer.pid);
    Some(peers)
}

/// The state directory of an open owner lock file. The kernel marks an
/// unlinked file; its daemon still serves that directory.
#[cfg(target_os = "linux")]
fn owner_lock_dir(target: &std::path::Path) -> Option<std::path::PathBuf> {
    let target = target.to_str()?;
    let target = std::path::Path::new(target.strip_suffix(" (deleted)").unwrap_or(target));
    (target.file_name()? == super::DAEMON_OWNER_LOCK_FILE)
        .then(|| target.parent().map(std::path::Path::to_path_buf))
        .flatten()
}

#[cfg(target_os = "linux")]
fn is_daemon(argv: &[u8]) -> bool {
    let mut argv = argv.split(|byte| *byte == 0);
    let Some(exe) = argv.next() else { return false };
    let name = exe.rsplit(|byte| *byte == b'/').next().unwrap_or_default();
    name.starts_with(b"homeboy") && argv.next() == Some(b"daemon") && argv.next() == Some(b"serve")
}

#[cfg(target_os = "linux")]
fn service_unit(cgroup: &str) -> Option<&str> {
    // A caller's login session or a wrapper under an unrelated service does
    // not establish ownership of the runner daemon.
    cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .flat_map(|path| path.split('/'))
        .find(|part| {
            part.starts_with("homeboy-runner")
                && part.ends_with(".service")
                && *part != JOB_TREE_UNIT
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn inventory_matches_open_store_not_state_directory_or_command_text() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("store.sqlite");
        let other = root.path().join("other.sqlite");
        std::fs::write(&db, "store").unwrap();
        std::fs::write(&other, "other").unwrap();
        let procfs = root.path().join("proc");
        for (pid, store, serve, cgroup) in [
            (21, &db, true, "0::/user.slice/homeboy-runner.service"),
            (22, &db, true, "0::/user.slice/session.scope"),
            (23, &other, true, "0::/user.slice/homeboy-runner.service"),
            (24, &db, false, "0::/user.slice/session.scope"),
            (
                25,
                &db,
                true,
                "0::/user.slice/homeboy-runner-jobs.service/jobs/1",
            ),
        ] {
            let process = procfs.join(pid.to_string());
            std::fs::create_dir_all(process.join("fd")).unwrap();
            let argv: &[u8] = if serve {
                b"/bin/homeboy\0daemon\0serve\0--state-dir\0/tmp/other\0"
            } else {
                b"sh\0-c\0homeboy daemon serve\0"
            };
            std::fs::write(process.join("cmdline"), argv).unwrap();
            std::fs::write(process.join("cgroup"), cgroup).unwrap();
            symlink(store, process.join("fd/4")).unwrap();
        }
        let peers = peers_in(&db, &procfs).unwrap();
        assert_eq!(
            peers.iter().map(|peer| peer.pid).collect::<Vec<_>>(),
            [21, 22, 25]
        );
        assert_eq!(peers[0].service.as_deref(), Some("homeboy-runner.service"));
        assert_eq!(peers[1].service, None);
        assert_eq!(peers[2].service, None, "a job's daemon is not a service");

        // Neither peer names the scope it serves yet, so nothing is proven.
        let scope = std::fs::canonicalize(root.path()).unwrap().join("scope");
        let other = scope.with_file_name("other-scope");
        for dir in [&scope, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("owner.lock"), "").unwrap();
        }
        assert!(may_serve(Some(&peers), 0, &other));
        for pid in ["21", "22", "25"] {
            symlink(scope.join("owner.lock"), procfs.join(pid).join("fd/5")).unwrap();
        }
        let peers = peers_in(&db, &procfs).unwrap();
        assert!(may_serve(Some(&peers), 0, &scope));
        assert!(!may_serve(Some(&peers), 0, &other));
        assert!(!may_serve(Some(&peers[..1]), 21, &scope), "own process");
        assert!(may_serve(None, 0, &other), "no inventory proves nothing");
    }

    #[test]
    fn an_unlinked_owner_lock_still_names_its_directory() {
        assert_eq!(
            owner_lock_dir(std::path::Path::new("/state/a/owner.lock (deleted)")),
            Some("/state/a".into())
        );
        assert_eq!(
            owner_lock_dir(std::path::Path::new("/state/a/state.json")),
            None
        );
    }
}
