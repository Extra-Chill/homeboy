//! Follow a durable child's output while its supervisor holds custody.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use homeboy_core::daemon::runner_exec_job::{self, PROGRESS_LINE_PREFIX};
use homeboy_core::io::output_file::{write_output_file_atomically, OutputWriteOptions};
use homeboy_core::redaction::RedactionPolicy;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{CommandHeartbeat, JobCgroup, RunnerCommandProgressSink};
use crate::progress::{decode_child_progress_line, redact_child_progress};

#[cfg(test)]
mod tests;

const POSITION_FILE: &str = "output-position.json";
type SecretMask = Box<dyn Fn(&str) -> String + Send>;

#[derive(Default, Serialize, Deserialize)]
struct Position {
    stdout: u64,
    stderr: u64,
}

pub(super) struct DurableOutput {
    dir: PathBuf,
    // None means no saved position (a child started by an older daemon).
    position: Option<Position>,
    mask: Option<SecretMask>,
    sink: RunnerCommandProgressSink,
    heartbeat: CommandHeartbeat,
}

impl DurableOutput {
    pub(super) fn start(
        dir: &Path,
        pid: u32,
        started: Instant,
        sink: RunnerCommandProgressSink,
    ) -> Self {
        Self::new(
            dir,
            Some(Position::default()),
            CommandHeartbeat::new(pid, started, Duration::ZERO),
            sink,
        )
    }

    pub(super) fn resume(
        dir: &Path,
        pid: u32,
        elapsed: Duration,
        sink: RunnerCommandProgressSink,
    ) -> Self {
        let position = fs::read(dir.join(POSITION_FILE));
        let (position, readable) = match position {
            Ok(bytes) => (serde_json::from_slice(&bytes).ok(), false),
            Err(error) => (None, error.kind() == io::ErrorKind::NotFound),
        };
        let can_follow = readable || position.is_some();
        let mut output = Self::new(
            dir,
            position,
            CommandHeartbeat::new(pid, Instant::now(), elapsed),
            sink,
        );
        if !can_follow {
            output.mask = None;
        }
        output
    }

    fn new(
        dir: &Path,
        position: Option<Position>,
        heartbeat: CommandHeartbeat,
        sink: RunnerCommandProgressSink,
    ) -> Self {
        Self {
            dir: dir.to_path_buf(),
            position,
            mask: runner_exec_job::output_secret_mask(dir).map(|mask| Box::new(mask) as _),
            sink,
            heartbeat,
        }
    }

    pub(super) fn initialize_position(dir: &Path) {
        save_position(dir, &Position::default());
    }

    pub(super) fn poll(&mut self, finished: bool, cgroup: Option<&JobCgroup>) {
        if !finished {
            self.heartbeat.poll(&self.sink, cgroup);
        }
        let Some(mask) = self.mask.as_deref() else {
            return;
        };
        if Self::follow(&self.dir, &self.sink, &mut self.position, finished, mask).unwrap_or(false)
        {
            // Checkpoint after events, so a crash before the rename can repeat
            // this batch but cannot skip it.
            if let Some(position) = &self.position {
                save_position(&self.dir, position);
            }
        }
    }

    fn follow(
        dir: &Path,
        sink: &RunnerCommandProgressSink,
        position: &mut Option<Position>,
        finished: bool,
        mask: &dyn Fn(&str) -> String,
    ) -> io::Result<bool> {
        let stdout = runner_exec_job::stdout_path(dir);
        let stderr = runner_exec_job::stderr_path(dir);
        let Some(saved) = position else {
            let stderr = fs::metadata(stderr)?.len();
            let mut stdout = OutputLines::open(&stdout, 0)?;
            let mut latest = None;
            while let Some(line) = stdout.next(false)? {
                if let Some(progress) = decode_child_progress_line(&line) {
                    latest = Some(progress);
                }
            }
            if let Some(progress) = latest {
                let _ = sink(redact_child_progress(progress, mask));
            }
            *position = Some(Position {
                stdout: stdout.end,
                stderr,
            });
            return Ok(true);
        };
        let mut changed = false;
        for (path, offset, stderr) in [
            (stdout, &mut saved.stdout, false),
            (stderr, &mut saved.stderr, true),
        ] {
            let Ok(mut lines) = OutputLines::open(&path, *offset) else {
                continue;
            };
            let mut text = String::new();
            while let Ok(Some(line)) = lines.next(finished) {
                if line.starts_with(PROGRESS_LINE_PREFIX) {
                    emit_output(sink, mask, stderr, &mut text);
                    if !stderr && line.ends_with('\n') {
                        if let Some(progress) = decode_child_progress_line(&line) {
                            let _ = sink(redact_child_progress(progress, mask));
                        }
                    }
                } else {
                    text.push_str(&line);
                }
            }
            emit_output(sink, mask, stderr, &mut text);
            changed |= *offset != lines.offset;
            *offset = lines.offset;
        }
        Ok(changed)
    }
}

fn emit_output(
    sink: &RunnerCommandProgressSink,
    mask: &dyn Fn(&str) -> String,
    stderr: bool,
    text: &mut String,
) {
    if !text.is_empty() {
        let text = RedactionPolicy::default().redact_string(&mask(&std::mem::take(text)));
        let _ = sink(json!({"phase": "command_output", "stderr": stderr, "text": text}));
    }
}

fn save_position(dir: &Path, position: &Position) {
    if let Ok(bytes) = serde_json::to_vec(position) {
        let _ = write_output_file_atomically(
            dir.join(POSITION_FILE),
            bytes,
            OutputWriteOptions::file(),
        );
    }
}

/// Read a snapshot of the append-only file. Advance the committed position
/// only past delivered lines, never into a live partial line.
struct OutputLines {
    reader: BufReader<io::Take<File>>,
    offset: u64,
    end: u64,
    skip_fragment: bool,
    buffer: Vec<u8>,
}

impl OutputLines {
    fn open(path: &Path, offset: u64) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let end = file.metadata()?.len();
        let mut skip_fragment = false;
        if offset > 0 {
            file.seek(SeekFrom::Start(offset - 1))?;
            let mut previous = [0];
            file.read_exact(&mut previous)?;
            // A legacy snapshot can end mid-line. Do not emit its suffix.
            skip_fragment = previous[0] != b'\n';
        }
        Ok(Self {
            reader: BufReader::new(file.take(end.saturating_sub(offset))),
            offset,
            end,
            skip_fragment,
            buffer: Vec::new(),
        })
    }

    fn next(&mut self, finished: bool) -> io::Result<Option<String>> {
        loop {
            self.buffer.clear();
            let len = self.reader.read_until(b'\n', &mut self.buffer)?;
            if len == 0 || (!finished && !self.buffer.ends_with(b"\n")) {
                return Ok(None);
            }
            self.offset += len as u64;
            if !std::mem::take(&mut self.skip_fragment) {
                return Ok(Some(String::from_utf8_lossy(&self.buffer).into_owned()));
            }
        }
    }
}
