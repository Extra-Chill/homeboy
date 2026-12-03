//! Bounded byte capture for streams and already-buffered output.

use std::io::{self, Read};

#[derive(Clone, Copy)]
pub enum CaptureMode {
    /// Keep the prefix and stop as soon as an extra byte proves truncation.
    Prefix,
    /// Keep the prefix but drain the stream to EOF.
    DrainPrefix,
    /// Drain the stream, keeping its most recent bytes.
    Tail,
}

#[derive(Debug)]
pub struct BoundedRead {
    pub bytes: Vec<u8>,
    pub seen_bytes: usize,
    pub truncated: bool,
}

/// Read without retaining more than `limit` bytes. `seen_bytes` counts only
/// bytes actually read. A read failure is returned even after truncation if
/// the mode calls for draining to EOF.
pub fn read_bounded(reader: impl Read, limit: usize, mode: CaptureMode) -> io::Result<BoundedRead> {
    read_bounded_observing(reader, limit, mode, |_| {})
}

/// Like `read_bounded`, with an observer for each raw chunk before it is clipped.
pub fn read_bounded_observing(
    mut reader: impl Read,
    limit: usize,
    mode: CaptureMode,
    mut observe: impl FnMut(&[u8]),
) -> io::Result<BoundedRead> {
    let mut retained = Vec::new();
    let mut seen_bytes = 0usize;
    let mut buffer = [0; 8192];
    loop {
        let capacity = match mode {
            CaptureMode::Prefix => (limit - retained.len()).saturating_add(1).min(buffer.len()),
            _ => buffer.len(),
        };
        let count = match reader.read(&mut buffer[..capacity]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &buffer[..count];
        observe(chunk);
        seen_bytes = seen_bytes.saturating_add(count);
        match mode {
            CaptureMode::Tail => append_tail(&mut retained, chunk, limit),
            _ => {
                let keep = count.min(limit - retained.len());
                retained.extend_from_slice(&chunk[..keep]);
                if matches!(mode, CaptureMode::Prefix) && keep < count {
                    break;
                }
            }
        }
    }
    Ok(BoundedRead {
        truncated: seen_bytes > retained.len(),
        bytes: retained,
        seen_bytes,
    })
}

/// Append a chunk to a trailing window without growing it beyond `limit`.
pub fn append_tail(bytes: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    let chunk = &chunk[chunk.len().saturating_sub(limit)..];
    let discard = bytes.len().saturating_sub(limit - chunk.len());
    bytes.drain(..discard);
    bytes.extend_from_slice(chunk);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_read_preserves_retention_and_surfaces_midstream_errors() {
        use CaptureMode::{DrainPrefix, Prefix, Tail};

        for (mode, limit, fail, expected) in [
            (Prefix, 4, false, Ok((&b"abcd"[..], 5, true))),
            (DrainPrefix, 4, false, Ok((&b"abcd"[..], 6, true))),
            (Tail, 4, false, Ok((&b"cdef"[..], 6, true))),
            (Tail, 6, false, Ok((&b"abcdef"[..], 6, false))),
            (Tail, 0, false, Ok((&b""[..], 6, true))),
            (Prefix, 4, true, Ok((&b"abcd"[..], 5, true))),
            (Prefix, 6, true, Err("mid-stream failure")),
            (DrainPrefix, 4, true, Err("mid-stream failure")),
            (Tail, 4, true, Err("mid-stream failure")),
        ] {
            struct FailingReader;
            impl Read for FailingReader {
                fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                    Err(io::Error::other("mid-stream failure"))
                }
            }

            let input = &b"abcdef"[..];
            let result = if fail {
                read_bounded(input.chain(FailingReader), limit, mode)
            } else {
                read_bounded(input, limit, mode)
            };
            let actual = result.as_ref().map(|capture| {
                (
                    capture.bytes.as_slice(),
                    capture.seen_bytes,
                    capture.truncated,
                )
            });
            assert_eq!(
                actual.map_err(ToString::to_string),
                expected.map_err(str::to_string)
            );
        }
    }
}
