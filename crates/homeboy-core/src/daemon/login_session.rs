//! Whether a process still belongs to a live macOS login session.
//!
//! Logging out of macOS tears down the user's bootstrap domain. A daemon that
//! outlives it can no longer reach the directory service, so neither it nor
//! anything it spawns can look up its own user, and `ssh` exits with "No user
//! exists for uid" (#21146). Children inherit the dead domain, so the daemon
//! cannot start a working successor: a process that still resolves its user,
//! normally the next `homeboy` command, has to replace it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::DaemonState;

/// The identity endpoint's field for the daemon's own [`own_user_resolves`].
pub(super) const OWN_USER_RESOLVES: &str = "own_user_resolves";

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const REPORT_TIMEOUT: Duration = Duration::from_secs(4);

/// Whether a child of this process can look up its own user. Only macOS ties
/// that lookup to the login session, so every other platform answers yes.
///
/// A child is asked because it is in the position `ssh` is in, with no lookup
/// cached from before the logout. No answer is not proof of a lost session.
pub(super) fn own_user_resolves() -> bool {
    !cfg!(target_os = "macos") || !child_reports_unknown_user().unwrap_or(false)
}

fn child_reports_unknown_user() -> std::io::Result<bool> {
    let mut child = Command::new("/usr/bin/id")
        .arg("-un")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // `id -un` prints the bare uid when no user has it.
    let name = child.wait_with_output()?.stdout;
    let uid = unsafe { libc::geteuid() }.to_string();
    Ok(String::from_utf8_lossy(&name).trim() == uid)
}

/// Whether `state`'s live daemon lost its login session and this process can
/// replace it with one that has a session.
pub(super) fn replaceable_loss(state: &DaemonState) -> bool {
    cfg!(target_os = "macos")
        && state.pid != std::process::id()
        && replaceable_loss_with(|| daemon_own_user_resolves(state), own_user_resolves)
}

/// A caller in the same dead session would only start another broken daemon,
/// so it sees nothing to replace.
pub(super) fn replaceable_loss_with(
    daemon_resolves: impl FnOnce() -> bool,
    caller_resolves: impl FnOnce() -> bool,
) -> bool {
    !daemon_resolves() && caller_resolves()
}

/// The daemon's own answer. An unreachable daemon, or one from before this
/// field existed, has not reported a loss.
fn daemon_own_user_resolves(state: &DaemonState) -> bool {
    let url = format!(
        "http://{}/lifecycle/identity?nonce={}",
        state.address,
        uuid::Uuid::new_v4()
    );
    reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(REPORT_TIMEOUT)
        .build()
        .and_then(|client| client.get(url).send())
        .and_then(|response| response.json::<serde_json::Value>())
        .map_or(true, |identity| identity[OWN_USER_RESOLVES] != false)
}
