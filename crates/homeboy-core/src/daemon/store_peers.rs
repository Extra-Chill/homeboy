//! Read-only inventory of live daemons with the same SQLite store open.

use serde::{Deserialize, Serialize};

/// The unit that holds runner jobs' cgroups. It never serves a daemon itself:
/// a daemon inside it was started by a job and no service manager owns it.
pub const JOB_TREE_UNIT: &str = "homeboy-runner-jobs.service";

#[derive(Debug, Deserialize, Serialize)]
pub struct StorePeer {
    pub pid: u32,
    pub service: Option<String>,
}

pub fn store_peers() -> Vec<StorePeer> {
    crate::paths::observation_db()
        .map(|path| peers_at(&path))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn peers_at(_: &std::path::Path) -> Vec<StorePeer> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn peers_at(path: &std::path::Path) -> Vec<StorePeer> {
    peers_in(path, std::path::Path::new("/proc"))
}

#[cfg(target_os = "linux")]
fn peers_in(path: &std::path::Path, procfs: &std::path::Path) -> Vec<StorePeer> {
    use std::os::unix::fs::MetadataExt;

    let Ok(store) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let Ok(procfs) = std::fs::read_dir(procfs) else {
        return Vec::new();
    };
    let mut peers: Vec<_> = procfs
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let process = entry.path();
            let argv = std::fs::read(process.join("cmdline")).ok()?;
            if !is_daemon(&argv)
                || !std::fs::read_dir(process.join("fd"))
                    .ok()?
                    .flatten()
                    .any(|fd| {
                        std::fs::metadata(fd.path()).is_ok_and(|file| {
                            file.dev() == store.dev() && file.ino() == store.ino()
                        })
                    })
            {
                return None;
            }
            let service = std::fs::read_to_string(process.join("cgroup"))
                .ok()
                .and_then(|text| service_unit(&text).map(str::to_owned));
            Some(StorePeer { pid, service })
        })
        .collect();
    peers.sort_by_key(|peer| peer.pid);
    peers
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
        let peers = peers_in(&db, &procfs);
        assert_eq!(
            peers.iter().map(|peer| peer.pid).collect::<Vec<_>>(),
            [21, 22, 25]
        );
        assert_eq!(peers[0].service.as_deref(), Some("homeboy-runner.service"));
        assert_eq!(peers[1].service, None);
        assert_eq!(peers[2].service, None, "a job's daemon is not a service");
    }
}
