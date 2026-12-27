//! Which service manager, if any, owns the running `daemon serve` (#17387).
//!
//! A service manager (a systemd unit with `Restart=always`, a launchd job)
//! restarts the daemon itself whenever it exits. Homeboy must never start a
//! second daemon beside it: that one takes the owner lock and the manager's
//! own restart then crash-loops. The serving process records its manager in
//! the lease, so every CLI path can see who owns the restart.
//!
//! Detection uses what the manager itself sets. systemd sets `INVOCATION_ID`
//! for every process it starts for a unit, and launchd sets
//! `XPC_SERVICE_NAME`. Both are inherited by descendants (a shell in a
//! terminal that runs as a user service, a test harness running in a CI
//! unit), so the variable only counts when the manager is also the serving
//! process's direct parent. A daemon Homeboy's CLI launches has the CLI as
//! its parent at startup, and is launched without these variables, so it is
//! never mistaken for managed even after it is reparented.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::store_peers::{store_peers, StorePeer};
use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonServiceManager {
    Systemd,
    Launchd,
}

impl DaemonServiceManager {
    /// The variables each manager sets for the processes it starts.
    pub(super) const ENV_VARS: [&'static str; 2] = ["INVOCATION_ID", "XPC_SERVICE_NAME"];

    /// The manager that started this process directly, if any.
    pub fn detect() -> Option<Self> {
        Self::detect_from(
            |key| std::env::var(key).ok().filter(|value| !value.is_empty()),
            parent_process_name().as_deref(),
        )
    }

    fn detect_from(var: impl Fn(&str) -> Option<String>, parent: Option<&str>) -> Option<Self> {
        match parent? {
            "systemd" if var("INVOCATION_ID").is_some() => Some(Self::Systemd),
            // macOS terminal sessions carry `XPC_SERVICE_NAME=0`.
            "launchd" if var("XPC_SERVICE_NAME").is_some_and(|name| name != "0") => {
                Some(Self::Launchd)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Launchd => "launchd",
        }
    }
}

const OWNER_FILE: &str = "service-manager-owner";

/// Persist ownership independently of the ephemeral lease. A manager's restart
/// delay must not become permission for a CLI, or another scope's daemon, to
/// take over its work. Removing the daemon state directory explicitly resets
/// this ownership declaration.
pub(super) fn record_owner(manager: DaemonServiceManager) -> crate::error::Result<()> {
    let path = crate::paths::daemon_state_file()?.with_file_name(OWNER_FILE);
    std::fs::write(&path, manager.as_str()).map_err(|error| {
        crate::error::Error::internal_io(
            error.to_string(),
            Some(format!("write {}", path.display())),
        )
    })
}

/// Whether `state_dir`'s daemon is restarted by a service manager. Such a
/// daemon that is down is between restarts, not gone.
pub(super) fn manager_restarts(state_dir: &std::path::Path) -> bool {
    !matches!(state_dir.join(OWNER_FILE).try_exists(), Ok(false))
}

/// The service-managed daemon that already serves this store, described for
/// an operator. While one exists, no other daemon is spawned on the store.
pub(super) fn managed_store_peer() -> Option<String> {
    store_peers().iter().find_map(describe_managed_peer)
}

fn describe_managed_peer(peer: &StorePeer) -> Option<String> {
    let service = peer.service.as_deref()?;
    Some(format!(
        "{service} (pid {}) already serves this Homeboy store",
        peer.pid
    ))
}

pub(super) fn managed_peer_refusal(peer: &str) -> Error {
    Error::internal_unexpected(format!("{peer}; refusing to spawn another daemon")).with_hint(
        format!(
            "Set {} to the service daemon's state directory, or use its Lab runner connection.",
            crate::paths::DAEMON_STATE_DIR_ENV
        ),
    )
}

/// Clients can leave the default scope only for one unambiguous managed peer.
/// The caller still verifies that this peer published a live lease there.
pub(super) fn client_store_peer(
    explicit_dir: bool,
    peers: &[StorePeer],
) -> Result<Option<(u32, &Path, String)>> {
    let mut managed = peers
        .iter()
        .filter_map(|peer| Some((peer, describe_managed_peer(peer)?)));
    let Some((peer, description)) = managed.next() else {
        return Ok(None);
    };
    if !explicit_dir && managed.next().is_none() {
        if let [dir] = peer.state_dirs.as_slice() {
            return Ok(Some((peer.pid, dir, description)));
        }
    }
    Err(managed_peer_refusal(&description))
}

pub(super) fn refuse_managed_spawn() -> Result<()> {
    if let Some(peer) = managed_store_peer() {
        return Err(managed_peer_refusal(&peer));
    }
    let path = crate::paths::daemon_state_file()?.with_file_name(OWNER_FILE);
    match std::fs::read_to_string(&path) {
        Ok(manager) => Err(crate::error::Error::internal_unexpected(format!(
            "daemon is owned by service manager {}; Homeboy does not spawn its replacement",
            manager.trim()
        ))
        .with_hint(
            "Restart it through its service manager; recovery: homeboy daemon ensure-running"
                .to_string(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(crate::error::Error::internal_io(
            error.to_string(),
            Some(format!("read {}", path.display())),
        )),
    }
}

/// Basename of this process's parent executable.
fn parent_process_name() -> Option<String> {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions and cannot fail.
        let ppid = unsafe { libc::getppid() };
        let output = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &ppid.to_string()])
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let comm = String::from_utf8_lossy(&output.stdout).trim().to_string();
        std::path::Path::new(&comm)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_requires_one_managed_peer_with_one_known_directory() {
        let peer = |pid, service: Option<&str>, dirs: &[&str]| StorePeer {
            pid,
            service: service.map(str::to_owned),
            state_dirs: dirs.iter().map(std::path::PathBuf::from).collect(),
        };
        let managed = |dirs: &[&str]| peer(21, Some("homeboy-runner.service"), dirs);
        let known = [managed(&["/service"])];
        let two_peers = [
            managed(&["/service"]),
            peer(22, Some("homeboy-runner-other.service"), &["/other"]),
        ];
        let unknown = [managed(&[])];
        let two_dirs = [managed(&["/service", "/other"])];
        let unmanaged = [peer(22, None, &["/other"])];
        let cases: [(_, _, &[StorePeer], _); 6] = [
            ("unique", false, &known, Ok(Some("/service"))),
            ("explicit", true, &known, Err(())),
            ("two peers", false, &two_peers, Err(())),
            ("no directory", false, &unknown, Err(())),
            ("two directories", false, &two_dirs, Err(())),
            ("unmanaged", false, &unmanaged, Ok(None)),
        ];
        for (case, explicit, peers, expected) in cases {
            match client_store_peer(explicit, peers) {
                Ok(candidate) => assert_eq!(
                    candidate.map(|(_, dir, _)| dir),
                    expected.unwrap().map(Path::new),
                    "{case}"
                ),
                Err(error) => {
                    assert!(expected.is_err(), "{case}: {error}");
                    assert!(error.to_string().contains("refusing to spawn"), "{case}");
                    assert!(
                        error
                            .hints
                            .iter()
                            .any(|hint| hint.message.contains(crate::paths::DAEMON_STATE_DIR_ENV)),
                        "{case}"
                    );
                }
            }
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        }
    }

    /// The manager variables leak into descendants; only a direct child of the
    /// manager that also carries its variable is owned by it. A daemon launched
    /// by the Homeboy CLI, a shell, or a test harness is not.
    #[test]
    fn only_a_direct_child_carrying_the_manager_variable_is_managed() {
        let inherited = [("INVOCATION_ID", "abc"), ("XPC_SERVICE_NAME", "com.x")];
        let cases: &[(&[(&str, &str)], Option<&str>, Option<DaemonServiceManager>)] = &[
            (
                &[("INVOCATION_ID", "abc")],
                Some("systemd"),
                Some(DaemonServiceManager::Systemd),
            ),
            (
                &[("XPC_SERVICE_NAME", "com.extrachill.homeboy")],
                Some("launchd"),
                Some(DaemonServiceManager::Launchd),
            ),
            (&inherited, Some("homeboy"), None),
            (&inherited, Some("bash"), None),
            (&inherited, Some("cargo"), None),
            (&inherited, None, None),
            (&[], Some("systemd"), None),
            (&[("XPC_SERVICE_NAME", "0")], Some("launchd"), None),
        ];
        for (vars, parent, expected) in cases {
            assert_eq!(
                DaemonServiceManager::detect_from(env(vars), *parent),
                *expected,
                "vars={vars:?} parent={parent:?}"
            );
        }
    }
}
