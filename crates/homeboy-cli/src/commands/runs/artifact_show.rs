//! Bounded, read-only inspection of recorded artifact contents.
use homeboy_engine_primitives::bounded_io::{read_bounded, CaptureMode};
use std::io::Read;

use homeboy::core::observation::{runs_service, ArtifactRecord, ObservationStore};
use homeboy::core::{Error, Result};

use super::{CmdResult, RunsArtifactShowArgs};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;
const MAX_LINES: usize = 200;
const MAX_LINE_CHARS: usize = 300;

pub(crate) fn run(args: RunsArtifactShowArgs) -> CmdResult<String> {
    let store = ObservationStore::open_readonly()?;
    show(&store, args)
}

pub(super) fn show(store: &ObservationStore, args: RunsArtifactShowArgs) -> CmdResult<String> {
    let run = runs_service::require_run(store, &args.run_id)?;
    let artifact = runs_service::resolve_recorded_artifact(store, &run.id, &args.artifact_id)?;
    let bytes = read_artifact(&artifact, MAX_INPUT_BYTES)?;
    let content = std::str::from_utf8(&bytes)
        .map_err(|_| Error::invalid_argument("artifact_id", "artifact is not UTF-8 text"))?;
    let lines = match args.grep {
        Some(pattern) => content
            .lines()
            .filter_map(|line| {
                let offset = line.find(&pattern)?;
                // A diagnostic may be a single compact JSON line. Keep the
                // match in the excerpt even when it is far into that line.
                let start = line[..offset]
                    .char_indices()
                    .rev()
                    .nth(39)
                    .map_or(0, |(index, _)| index);
                Some(if start == 0 {
                    line.to_owned()
                } else {
                    format!("…{}", &line[start..])
                })
            })
            .take(MAX_LINES)
            .collect::<Vec<_>>(),
        None => {
            let count = args.tail.unwrap_or(40).min(MAX_LINES);
            let mut lines = content
                .lines()
                .rev()
                .take(count)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            lines.reverse();
            lines
        }
    };
    let mut output = String::new();
    for line in lines {
        output.push_str(&homeboy_engine_primitives::text::truncate_chars(
            &line,
            MAX_LINE_CHARS,
            "…",
        ));
        output.push('\n');
    }
    Ok((output, 0))
}

pub(crate) fn read_artifact(artifact: &ArtifactRecord, max_bytes: u64) -> Result<Vec<u8>> {
    use runs_service::ArtifactStorage;
    match runs_service::classify_artifact_storage(artifact) {
        ArtifactStorage::LocalFile if std::path::Path::new(&artifact.path).is_file() => {
            let file = std::fs::File::open(&artifact.path).map_err(|error| {
                Error::internal_io(error.to_string(), Some("open artifact".into()))
            })?;
            read_artifact_bytes(file, max_bytes)
        }
        ArtifactStorage::PublicUrl => {
            read_artifact_bytes(runs_service::open_public_artifact(artifact)?, max_bytes)
        }
        ArtifactStorage::Remote => {
            homeboy_lab_runner::read_remote_artifact(&artifact.path, max_bytes)
        }
        _ => Err(Error::invalid_argument(
            "artifact_id",
            "artifact bytes are not available as a file",
        )),
    }
}

fn read_artifact_bytes(reader: impl Read, max_bytes: u64) -> Result<Vec<u8>> {
    let capture = read_bounded(
        reader,
        usize::try_from(max_bytes).unwrap_or(usize::MAX),
        CaptureMode::Prefix,
    )
    .map_err(|error| Error::internal_io(error.to_string(), Some("read artifact".into())))?;
    if capture.truncated {
        return Err(Error::invalid_argument(
            "artifact_id",
            format!("artifact exceeds the {max_bytes} byte read limit"),
        ));
    }
    Ok(capture.bytes)
}
