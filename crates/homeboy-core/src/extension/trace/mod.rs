//! Kind-agnostic trace evidence types.
//!
//! Trace runs only as an extension-declared workload kind
//! (`homeboy workload run --kind trace`). What stays in core is what other
//! owners read: the rig spec's probe and span declarations, and the
//! browser-evidence adapters `runs report browser-evidence-compare` applies.

pub mod browser_evidence;
pub mod probes;
pub mod spans;

pub use browser_evidence::{
    trace_browser_artifact_map_fields, trace_browser_evidence_adapters,
    trace_browser_summary_extract, trace_browser_summary_has_signal, TraceBrowserSummaryExtraction,
};
pub use probes::TraceProbeConfig;
pub use spans::TraceSpanMetadata;
