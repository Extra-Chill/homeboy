//! Build failure fingerprints at the workflow driver boundary, not during advance.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

use regex::Regex;

use crate::workflow::advance::FailureFingerprint;

const MAX_SCAN_BYTES: u64 = 64 * 1024;

/// A missing exit code or diagnostic is not evidence of a repeated failure
/// (e.g. a timeout or an old combined log).
pub(super) fn fingerprint(job_id: &str) -> Option<FailureFingerprint> {
    let exit_code = super::step_job::recorded_step_exit_code(job_id)?;
    let dir = super::step_job::step_job_dir(job_id).ok()?;
    let stderr = File::open(super::workflow_exec_logs::stderr_path(&dir)).ok()?;
    fingerprint_stderr(exit_code, stderr)
}

fn fingerprint_stderr(exit_code: i32, mut stderr: File) -> Option<FailureFingerprint> {
    let truncated = stderr.metadata().ok()?.len() > MAX_SCAN_BYTES;
    let mut read_limit = MAX_SCAN_BYTES;
    if truncated {
        // Include one byte before the tail to detect a cut exactly at a line boundary.
        read_limit += 1;
        stderr.seek(SeekFrom::End(-(read_limit as i64))).ok()?;
    }
    let mut bytes = Vec::new();
    stderr.take(read_limit).read_to_end(&mut bytes).ok()?;
    let start = if truncated {
        bytes.iter().position(|b| *b == b'\n')? + 1
    } else {
        0
    };
    let error_line = normalized_error_line(&String::from_utf8_lossy(&bytes[start..]))?;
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
    // Prefer the terminal diagnostic over earlier progress and trailing stack frames.
    let lines = || stderr.lines().rev().map(str::trim);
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
    use std::io::Write;

    #[test]
    fn normalizes_last_error_instead_of_progress_or_stack_frames() {
        let a = "predicate failed on candidate\n/tmp/one.js:10\n\x1b[31m[2026-01-01T01:02:03.4Z] Error: spawn E2BIG /tmp/one.js request_id=one-123\x1b[0m\n    at spawn (/tmp/one.js:12)\nNode.js";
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

    #[test]
    fn different_terminal_errors_outrank_repeated_progress_in_long_logs() {
        let progress = "[triage] predicate failed on candidate\n";
        let fingerprint = |error: &str| {
            let mut stderr = tempfile::tempfile().unwrap();
            let long_progress = progress.repeat(MAX_SCAN_BYTES as usize / progress.len() + 1);
            write!(
                stderr,
                "{long_progress}{error}\n    at spawn (runner.js:12)\n"
            )
            .unwrap();
            stderr.rewind().unwrap();
            fingerprint_stderr(7, stderr).unwrap()
        };
        let first = fingerprint("Error: spawn E2BIG");
        let second = fingerprint("Error: connection reset");
        assert_eq!(first.error_line, "Error: spawn E2BIG");
        assert_eq!(second.error_line, "Error: connection reset");
        assert_ne!(first, second);
    }

    #[test]
    fn tail_discards_only_a_partial_first_line() {
        let tail = format!(
            "Error: invalid input\n{}",
            " ".repeat(MAX_SCAN_BYTES as usize - "Error: invalid input\n".len())
        );
        let fingerprint = |prefix: &str| {
            let mut stderr = tempfile::tempfile().unwrap();
            write!(stderr, "{prefix}{tail}").unwrap();
            stderr.rewind().unwrap();
            fingerprint_stderr(7, stderr)
        };
        assert!(fingerprint("progress: ").is_none());
        assert_eq!(
            fingerprint("progress\n").unwrap().error_line,
            "Error: invalid input"
        );
    }
}
