//! A positive-only, workspace-free lookup for Lab gate readiness.

use std::ffi::OsStr;
use std::path::Path;

use homeboy_engine_primitives::command_path::{resolve_command_on_path, runner_tool_path};
use serde_json::{json, Value};

use crate::{Error, Result};

pub const PATH: &str = "/gate-tools/resolve";
const MAX_NAMES: usize = 64;
const MAX_NAME_BYTES: usize = 128;

/// Only ordinary executable names, never paths or shell syntax.
pub fn valid_names(names: &[&str]) -> bool {
    !names.is_empty()
        && names.len() <= MAX_NAMES
        && names.iter().all(|name| {
            !name.is_empty()
                && name.len() <= MAX_NAME_BYTES
                && !matches!(*name, "." | "..")
                && name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+')
                })
        })
}

/// The default Lab gate PATH, before HOME isolation: the runtime directory
/// followed by the runner user's tools and the inherited PATH.
pub fn lab_gate_path(runtime: &Path) -> String {
    let home = crate::paths::home_root().ok();
    let inherited = std::env::var_os("PATH");
    let tools = runner_tool_path(home.as_deref(), inherited.as_deref())
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_string());
    match runtime.is_absolute().then(|| runtime.parent()).flatten() {
        Some(parent) => format!("{}:{tools}", parent.display()),
        None => tools,
    }
}

pub(super) fn resolve(body: Option<Value>) -> Result<Value> {
    let names = body
        .as_ref()
        .and_then(|body| body.get("names"))
        .and_then(Value::as_array)
        .filter(|names| names.len() <= MAX_NAMES)
        .and_then(|names| names.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .filter(|names| valid_names(names))
        .ok_or_else(|| {
            Error::invalid_argument("names", "expected a bounded list of bare executable names")
        })?;
    let runtime =
        super::launchable_executable().map_err(|error| Error::from_io_error(&error, None))?;
    let path = lab_gate_path(&runtime);
    // Relative entries would resolve against the daemon's cwd, not the gate's.
    // They cannot provide a positive answer without the gate workspace.
    let absolute_path = std::env::join_paths(
        std::env::split_paths(OsStr::new(&path)).filter(|entry| entry.is_absolute()),
    )
    .map_err(|_| Error::internal_unexpected("invalid runner tool search path"))?;
    let resolved: Vec<_> = names
        .into_iter()
        .filter(|name| resolve_command_on_path(name, &absolute_path).is_some())
        .collect();
    Ok(json!({"resolved": resolved}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_gate_tool_lookup_rejects_invalid_names() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            crate::api_jobs::JobStore::open_without_reconciliation(dir.path().join("jobs.db"))
                .unwrap();
        for names in [
            vec!["bin/sh"],
            vec!["sh"; MAX_NAMES + 1],
            vec!["a"; 0],
            vec!["a".repeat(MAX_NAME_BYTES + 1).as_str()],
        ] {
            let response = super::super::router::route_with_body(
                "POST",
                PATH,
                Some(json!({"names": names})),
                &store,
            );
            assert_eq!(response.status_code, 400);
        }
    }
}
