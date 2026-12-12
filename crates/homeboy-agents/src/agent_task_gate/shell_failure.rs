//! Best-effort statement attribution for flat POSIX verify programs.
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

/// Instrument only independent, literal command lines. Arbitrary shell source
/// (including pipelines, continuations and compound commands) runs untouched.
/// Keep the original argv in the receipt and use a separate file, not xtrace:
/// expanded arguments can contain secrets and traces can corrupt gate output.
pub(super) struct StatementTrace {
    file: tempfile::NamedTempFile,
    pub(super) program: String,
}

impl StatementTrace {
    pub(super) fn prepare(source: &str) -> Option<Self> {
        static SIMPLE_LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
                r#"^[\w./-]+(?:[ \t]+(?:[\w./:=,+%@~-]+|'[^'\r\n]*'|"[^"$`\\\r\n]*"))*(?:[ \t]+>&2)?$"#,
            )
            .expect("literal command line pattern")
        });
        if source.contains('\r') {
            return None;
        }
        let lines = source.lines().enumerate().filter_map(|(index, line)| {
            let line = line.trim_matches([' ', '\t']);
            (!line.is_empty() && !line.starts_with('#')).then_some((index, line))
        });
        let mut commands = Vec::new();
        for (index, line) in lines {
            let name = line.split_whitespace().next()?;
            if (line == "set -e" || line == "set -eu") && commands.is_empty() {
                continue;
            }
            if !SIMPLE_LINE.is_match(line)
                // A bare exit depends on the preceding statement's status.
                || (name == "exit" && line.strip_prefix("exit ").is_none_or(|code| {
                    code.parse::<u8>().is_err()
                }))
                || matches!(
                    name,
                    "." | "alias"
                        | "case"
                        | "command"
                        | "do"
                        | "done"
                        | "elif"
                        | "else"
                        | "esac"
                        | "eval"
                        | "exec"
                        | "fi"
                        | "for"
                        | "if"
                        | "set"
                        | "source"
                        | "then"
                        | "time"
                        | "trap"
                        | "until"
                        | "while"
                )
            {
                return None;
            }
            commands.push(index);
        }
        if commands.len() < 2 {
            return None;
        }
        let file = tempfile::NamedTempFile::new().ok()?;
        let path = homeboy_core::error::posix_quote_arg(file.path().to_str()?);
        let mut program = String::new();
        for (index, line) in source.lines().enumerate() {
            if commands.binary_search(&index).is_ok() {
                // With no shell control flow, a failing program exits in its
                // last entered statement (whether naturally, via exit or -e).
                program.push_str(&format!(
                    "{{ command printf '%s' {index} > {path}; }} 2>/dev/null || :\n"
                ));
            }
            program.push_str(line);
            program.push('\n');
        }
        Some(Self { file, program })
    }

    pub(super) fn failing_statement(&mut self, source: &str) -> Option<String> {
        let file = self.file.as_file_mut();
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut index = String::new();
        file.take(32).read_to_string(&mut index).ok()?;
        let line = source.lines().nth(index.parse::<usize>().ok()?)?.trim();
        Some(homeboy_core::redaction::redact_string(line))
    }
}
