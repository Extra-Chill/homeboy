use crate::error::{Error, Result};
use serde::Serialize;

use super::Server;

pub const PERSIST_SCOPE: &str =
    "local OpenSSH ControlMaster idle lifetime; not a remote server policy";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagedSshSession {
    pub control_path: String,
    pub persist: String,
    #[serde(skip)]
    pub runner: bool,
}

impl ManagedSshSession {
    pub fn from_auth(auth: &super::ServerAuth) -> Self {
        Self {
            control_path: expand_control_path(
                auth.session
                    .control_path
                    .as_deref()
                    .unwrap_or("~/.ssh/controlmasters/%h-%p-%r"),
            ),
            persist: auth.session.persist.clone(),
            runner: false,
        }
    }

    pub(super) fn from_server(server: &Server) -> Option<Self> {
        let mut session = Self::from_auth(server.auth.as_ref()?);
        session.runner = server.runner.is_some();
        Some(session)
    }
}

#[derive(Debug, Clone)]
pub struct ManagedSshSessionOutput {
    pub session: ManagedSshSession,
    pub live: bool,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

pub(super) fn ensure_control_path_parent(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            Error::internal_io(
                err.to_string(),
                Some(format!(
                    "create SSH control path directory {}",
                    parent.display()
                )),
            )
        })?;
    }
    Ok(())
}

fn expand_control_path(path: &str) -> String {
    shellexpand::tilde(path).to_string()
}

pub fn validate_persist(persist: &str) -> Result<()> {
    let valid = matches!(persist, "yes" | "no") || is_openssh_duration(persist);

    if valid {
        Ok(())
    } else {
        Err(Error::validation_invalid_argument(
            "auth.persist",
            "must be an OpenSSH ControlPersist value: yes, no, seconds, or a compound duration such as 4h or 1h30m",
            None,
            None,
        ))
    }
}

fn is_openssh_duration(persist: &str) -> bool {
    let mut remaining = persist.as_bytes();
    while !remaining.is_empty() {
        let digits = remaining
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return false;
        }
        remaining = &remaining[digits..];
        if remaining.is_empty() {
            return true;
        }
        if !matches!(remaining[0], b's' | b'm' | b'h' | b'd' | b'w') {
            return false;
        }
        remaining = &remaining[1..];
        if remaining.is_empty() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_persist_accepts_only_openssh_controlpersist_values() {
        for persist in ["yes", "no", "0", "4h", "1h30m"] {
            validate_persist(persist).expect(persist);
        }
        for persist in ["", "four hours", "1x", "01:30:00", "1h-30m"] {
            assert!(
                validate_persist(persist).is_err(),
                "{persist} should be rejected"
            );
        }
    }
}
