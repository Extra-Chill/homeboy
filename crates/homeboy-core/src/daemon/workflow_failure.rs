//! Build failure fingerprints at the workflow driver boundary, not during advance.

use std::fs::File;
use std::io::Read;
use std::sync::LazyLock;

use regex::Regex;

use crate::workflow::advance::FailureFingerprint;

/// Read only the start of stderr. A missing exit code or diagnostic is not
/// evidence of a repeated failure (e.g. a timeout or an old combined log).
pub(super) fn fingerprint(job_id: &str) -> Option<FailureFingerprint> {
    const MAX_SCAN_BYTES: u64 = 64 * 1024;
    let exit_code = super::step_job::recorded_step_exit_code(job_id)?;
    let dir = super::step_job::step_job_dir(job_id).ok()?;
    let mut bytes = Vec::new();
    File::open(super::workflow_exec_logs::stderr_path(&dir))
        .ok()?
        .take(MAX_SCAN_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_SCAN_BYTES {
        let end = bytes[..MAX_SCAN_BYTES as usize]
            .iter()
            .rposition(|b| *b == b'\n')?;
        bytes.truncate(end + 1);
    }
    let error_line = normalized_error_line(&String::from_utf8_lossy(&bytes))?;
    Some(FailureFingerprint {
        exit_code,
        error_line,
    })
}

fn normalized_error_line(stderr: &str) -> Option<String> {
    static ANSI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:\w*(?:error|exception)(?:\[[^\]]+\])?:|fatal:|fail(?:ed)?\b|panicked at\b)",
        )
        .unwrap()
    });
    static VOLATILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?ix)"#,
            // ISO timestamps (including fractional seconds and offsets).
            r#"\[?\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b\]?"#,
            // UUIDs, long hex IDs and pointer addresses.
            r#"|\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b|\b(?:0x[0-9a-f]+|[0-9a-f]{12,})\b"#,
            // Labeled IDs and PIDs, including their label so it cannot match on its own.
            r#"|\b(?:[\w-]+[_-])?id\s*[:=]\s*[\w-]+|\bpid(?:\s*[:=]\s*|\s+)\d+\b"#,
            // Absolute or relative paths and file URLs, with optional locations.
            r#"|(?:file://|[a-z]:|\.{1,2}|\b[\w.-]+)?[/\\][^\s'"<>()\[\]{},;]+"#,
        )).unwrap()
    });
    let stderr = ANSI.replace_all(stderr, "");
    // Prefer a diagnostic over runtime banners, source excerpts and stack frames.
    let lines = || stderr.lines().map(str::trim);
    let line = lines()
        .find(|line| ERROR.is_match(line))
        .or_else(|| lines().find(|line| !line.is_empty()))?;
    let line = crate::redaction::redact_string(line);
    let line = VOLATILE.replace_all(&line, " ");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    // Don't bloat the checkpoint or compare truncated diagnostics as equal.
    (!line.is_empty() && line.len() <= 1024).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_first_error_instead_of_banners_or_stack_frames() {
        let a = "Node.js\n/tmp/one.js:10\n\x1b[31m[2026-01-01T01:02:03.4Z] Error: spawn E2BIG /tmp/one.js request_id=one-123\x1b[0m\nError: secondary";
        let b =
            "[2026-10-10T04:05:06+05:00] Error: spawn E2BIG C:\\temp\\two.js request_id=two-456";
        assert_eq!(
            normalized_error_line(a).as_deref(),
            Some("Error: spawn E2BIG")
        );
        assert_eq!(normalized_error_line(a), normalized_error_line(b));
        assert_ne!(
            normalized_error_line(a),
            normalized_error_line("ReferenceError: measuredOwner is not defined")
        );
        assert_eq!(normalized_error_line(" \n"), None);
        assert_eq!(
            normalized_error_line("Error: open src/lib.rs:40:2").as_deref(),
            Some("Error: open")
        );
    }
}
