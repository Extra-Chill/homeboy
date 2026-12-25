//! Rig state snapshot contract types (component filesystem/git snapshot).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Captured component state for one entry in a rig's components map.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ComponentSnapshot {
    /// Effective filesystem path used for the invocation.
    ///
    /// When a `--path` override (or any caller-supplied effective path) is in
    /// effect, this is the override path — not the rig-declared one — so the
    /// snapshot accurately reflects what the workload actually exercised.
    pub path: String,

    /// Rig-declared path that `path` was overridden away from, if any.
    ///
    /// Absent when `path` matches the rig spec. Present when the invocation
    /// pinned a different checkout via `--path` or another override, so
    /// callers can still see what the rig itself configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_path: Option<String>,

    /// `git rev-parse HEAD` for the path's repo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,

    /// `git rev-parse --abbrev-ref HEAD`, or `HEAD` when detached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Snapshot of every component in a rig at a moment in time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RigStateSnapshot {
    pub rig_id: String,
    pub captured_at: String,
    pub components: BTreeMap<String, ComponentSnapshot>,
}
