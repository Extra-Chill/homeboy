//! Shared bounded-stream capture metadata.
//!
//! Several execution paths (runner script capture, agent-task promotion,
//! agent-tool control plane, deploy/upgrade artifact reads, extension
//! self-checks) bound a captured stream to a retained-byte cap and record how
//! much was seen versus retained. They independently declared identical
//! truncation-metadata structs (`{ limit_bytes, seen_bytes, retained_bytes,
//! truncated }`). This module owns that single shared shape so the concept is
//! defined once and the serialized contract stays consistent across every
//! capture site.

pub use homeboy_extension_contract::StreamCaptureMetadata;

/// Retain the tail of already-buffered output for diagnostic text.
pub fn bound_captured_stream(bytes: &[u8], limit: usize) -> (String, StreamCaptureMetadata) {
    use homeboy_engine_primitives::bounded_io::{read_bounded, CaptureMode};

    let capture = read_bounded(bytes, limit, CaptureMode::Tail).expect("slice reads cannot fail");
    let metadata = StreamCaptureMetadata {
        limit_bytes: limit,
        seen_bytes: capture.seen_bytes,
        retained_bytes: capture.bytes.len(),
        truncated: capture.truncated,
    };
    (
        String::from_utf8_lossy(&capture.bytes).into_owned(),
        metadata,
    )
}
