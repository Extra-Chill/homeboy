//! Low-level execution primitives extracted from the homeboy engine.
//!
//! These modules are leaf utilities (shell quoting, command construction,
//! text helpers, run-directory management, templating, output parsing,
//! content hashing, and identifier helpers) that depend only on
//! `homeboy-error`. They live in their
//! own crate so they compile as an independent unit and are re-exported under
//! `crate::core::engine::*` in the main binary for source compatibility.

pub mod artifact_ref_scheme;
pub mod baseline;
pub mod bounded_io;
pub mod canonical_json;
pub mod cargo_target;
pub mod clock;
pub mod codebase_scan;
pub mod command;
pub mod command_path;
pub mod content_hash;
pub mod detail_output;
pub mod fs_index_lock;
pub mod git_remote_tracking_authority;
pub mod host_telemetry;
pub mod identifier;
pub mod local_files;
pub mod measurement;
pub mod metric_comparison;
pub mod output_parse;
pub mod phase_timing;
pub mod process_table;
pub mod provider_registry;
pub mod resource_usage;
pub mod shell;
pub mod template;
pub mod test_execution;
pub mod test_path;
pub mod text;
pub mod timestamp;
pub mod validation;
pub mod workload_compare;

pub use clock::{now_ms, now_rfc3339, now_secs};

// Re-exported so the `provider_registry!` / `provider_registry_arc!` expansions
// can reach `inventory` as `$crate::inventory` from any crate in the workspace
// without every one of them taking a direct dependency on it.
#[doc(hidden)]
pub use inventory;

pub use provider_registry::{
    declared_provider_registries, unregistered_provider_registry_ids, DeclaredProviderRegistry,
};
