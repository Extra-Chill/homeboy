//! Budgeted staging for SSH-backed `runner exec` output promotion.

use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use homeboy_core::error::{posix_quote_arg, Error, Result};
use homeboy_core::foreground_wait;
use homeboy_core::server::SshClient;
use homeboy_engine_primitives::command::SupervisedCommandTermination;

const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: u64 = 10_000;
const COPY_TIMEOUT: Duration = Duration::from_secs(120);
// Include tar headers, padding and extended path records in the wire cap.
const MAX_ARCHIVE_BYTES: u64 = MAX_BYTES + 32 * 1024 * 1024;

// Count apparent bytes (including sparse files) and all entries, including
// the root. Reject links so preflight and extraction agree on the copy scope.
const PREFLIGHT: &str = r#"
import os, stat, sys
source, max_bytes, max_entries, *roots = sys.argv[1:]
real_source = os.path.realpath(source)
if not any(os.path.commonpath((real_source, os.path.realpath(root))) == os.path.realpath(root)
           for root in roots):
    sys.exit('resolved path is outside the allowed roots; directories are copied recursively')
max_bytes, max_entries = int(max_bytes), int(max_entries)
entries, size = 0, 0
seen_links = set()

def visit(path):
    global entries, size
    info = os.lstat(path)
    entries += 1
    if stat.S_ISREG(info.st_mode):
        if info.st_nlink > 1:
            key = (info.st_dev, info.st_ino)
            if key in seen_links:
                sys.exit('artifact contains repeated hard-linked files: ' + repr(path))
            seen_links.add(key)
        size += info.st_size
    elif not stat.S_ISDIR(info.st_mode):
        sys.exit('artifact contains a symlink or special file: ' + repr(path))
    if size > max_bytes or entries > max_entries:
        print('over', size, entries)
        sys.exit(0)
    if stat.S_ISDIR(info.st_mode):
        with os.scandir(path) as children:
            for child in children:
                visit(child.path)

visit(source)
print('ok', size, entries)
"#;

pub(super) struct StagedArtifact {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

impl StagedArtifact {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) fn download(
    client: &SshClient,
    artifact_root: &Path,
    source: &Path,
    roots: &[String],
) -> Result<StagedArtifact> {
    let download = || download_in_scope(client, artifact_root, source, roots, COPY_TIMEOUT);
    if foreground_wait::current().is_some() {
        download()
    } else {
        foreground_wait::with_foreground_wait(Default::default(), download)
    }
}

fn download_in_scope(
    client: &SshClient,
    artifact_root: &Path,
    source: &Path,
    roots: &[String],
    copy_timeout: Duration,
) -> Result<StagedArtifact> {
    let fail = |details: String| {
        Error::validation_invalid_argument(
            "path",
            format!("runner exec artifact {}: {details}", source.display()),
            Some(source.display().to_string()),
            Some(vec![
                "Choose a smaller output file or directory.".to_string()
            ]),
        )
    };
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| fail("select a file or directory below the filesystem root".into()))?;
    let parent = source
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| fail("path has no parent directory".into()))?;
    foreground_wait::observe_signals();
    let probe_timeout = crate::readonly_probe::readonly_probe_timeout();
    let roots = roots
        .iter()
        .map(|root| posix_quote_arg(root))
        .collect::<Vec<_>>()
        .join(" ");
    let probe = client
        .stream_read_with_timeout(
            &format!(
                "exec python3 -c {} {} {MAX_BYTES} {MAX_ENTRIES} {roots}",
                posix_quote_arg(PREFLIGHT),
                posix_quote_arg(&Path::new(parent).join(name).to_string_lossy())
            ),
            probe_timeout,
            None,
            || false,
        )
        .map_err(|error| fail(format!("could not run preflight: {error}")))?;
    check_command(&probe, probe_timeout)
        .map_err(|error| fail(format!("preflight failed: {error}")))?;
    if probe.output.capture.stdout.truncated {
        return Err(fail("preflight result was truncated".into()));
    }
    let stdout = String::from_utf8_lossy(&probe.output.stdout);
    let fields: Vec<_> = stdout.split_whitespace().collect();
    match fields.as_slice() {
        [status @ ("ok" | "over"), bytes, entries] => {
            let bytes: u64 = bytes
                .parse()
                .map_err(|_| fail("invalid preflight byte count".into()))?;
            let entries: u64 = entries
                .parse()
                .map_err(|_| fail("invalid preflight entry count".into()))?;
            if *status != "ok" || bytes > MAX_BYTES || entries == 0 || entries > MAX_ENTRIES {
                return Err(fail(format!("preflight measured at least {bytes} bytes and {entries} entries; limits are {MAX_BYTES} bytes and {MAX_ENTRIES} entries")));
            }
        }
        _ => return Err(fail("invalid preflight result".into())),
    }

    let staging = artifact_root.join("runner-exec-attach");
    fs::create_dir_all(&staging)
        .map_err(|error| fail(format!("create transfer staging: {error}")))?;
    // An unnamed spool does not leave a partial archive even if the caller dies.
    let archive = tempfile::tempfile_in(&staging)
        .map_err(|error| fail(format!("create archive spool: {error}")))?;
    let spool = Arc::new(Mutex::new(ArchiveSpool {
        archive,
        bytes: 0,
        error: None,
    }));
    let sink = Arc::clone(&spool);
    let failed = Arc::new(AtomicBool::new(false));
    let sink_failed = Arc::clone(&failed);
    let transfer = client
        .stream_read_with_timeout(
            &format!(
                // bsdtar (macOS runners) otherwise adds AppleDouble `._*` entries.
                "unset TAR_OPTIONS; export COPYFILE_DISABLE=1; exec tar -cf - -C {} -- {}",
                posix_quote_arg(parent),
                posix_quote_arg(&format!("./{name}"))
            ),
            copy_timeout,
            Some(Arc::new(move |chunk, stderr| {
                if !stderr {
                    let mut sink = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    sink.append(chunk);
                    if sink.error.is_some() {
                        sink_failed.store(true, Ordering::Relaxed);
                    }
                }
            })),
            || failed.load(Ordering::Relaxed),
        )
        .map_err(|error| fail(format!("transfer failed: {error}")))?;
    let mut spool = spool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(error) = spool.error.take() {
        return Err(fail(format!("transfer failed: {error}")));
    }
    check_command(&transfer, copy_timeout)
        .map_err(|error| fail(format!("transfer failed: {error}")))?;
    spool
        .archive
        .rewind()
        .map_err(|error| fail(format!("rewind archive: {error}")))?;
    let directory = tempfile::tempdir_in(staging)
        .map_err(|error| fail(format!("create extraction staging: {error}")))?;
    unpack(&mut spool.archive, directory.path(), Path::new(name))
        .map_err(|error| fail(format!("unpack transfer: {error}")))?;
    Ok(StagedArtifact {
        path: directory.path().join(name),
        _directory: directory,
    })
}

fn check_command(
    result: &homeboy_engine_primitives::command::SupervisedCommandOutput,
    timeout: Duration,
) -> std::result::Result<(), String> {
    if result.cleanup_warning.is_some() {
        return Err("could not confirm transfer process cleanup".into());
    }
    let output = &result.output;
    match result.termination {
        SupervisedCommandTermination::Completed if output.status.success() => Ok(()),
        SupervisedCommandTermination::Completed => Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        SupervisedCommandTermination::Cancelled => Err("interrupted by caller".into()),
        _ => Err(format!("exceeded the {timeout:?} deadline")),
    }
}

struct ArchiveSpool {
    archive: File,
    bytes: u64,
    error: Option<io::Error>,
}

impl ArchiveSpool {
    fn append(&mut self, chunk: &[u8]) {
        if self.error.is_some() {
            return;
        }
        self.bytes += chunk.len() as u64;
        if self.bytes > MAX_ARCHIVE_BYTES {
            self.error = Some(io::Error::other(format!(
                "archive exceeds {MAX_ARCHIVE_BYTES} bytes"
            )));
        } else if let Err(error) = self.archive.write_all(chunk) {
            self.error = Some(error);
        }
    }
}

fn unpack(archive: &mut File, destination: &Path, root: &Path) -> io::Result<()> {
    let mut size = 0u64;
    let mut entries = 0;
    for entry in tar::Archive::new(archive).entries()? {
        if foreground_wait::stop_requested().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "interrupted by caller",
            ));
        }
        let mut entry = entry?;
        let entry_path = entry.path()?;
        let path = entry_path.strip_prefix(".").unwrap_or(&entry_path);
        let kind = entry.header().entry_type();
        if !path.starts_with(root)
            || path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || !(kind.is_file() || kind.is_dir())
        {
            return Err(io::Error::other("unexpected archive path or entry type"));
        }
        entries += 1;
        size = size.saturating_add(entry.size());
        if entries > MAX_ENTRIES || size > MAX_BYTES {
            return Err(io::Error::other(format!("artifact changed after preflight: measured {size} bytes and {entries} entries; limits are {MAX_BYTES} bytes and {MAX_ENTRIES} entries")));
        }
        if kind.is_dir() {
            // Scratch directories must remain writable for extraction and cleanup,
            // regardless of the source directory's mode.
            fs::create_dir_all(destination.join(path))?;
        } else if !entry.unpack_in(destination)? {
            return Err(io::Error::other(
                "archive entry escapes extraction directory",
            ));
        }
    }
    if foreground_wait::stop_requested().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "interrupted by caller",
        ));
    }
    if !destination.join(root).exists() {
        return Err(io::Error::other(
            "archive did not contain the requested path",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(source: &tempfile::TempDir) -> Vec<String> {
        vec![source.path().display().to_string()]
    }

    #[test]
    fn small_directory_is_staged_then_removed() {
        let runner = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        let source = runner.path().join("output with 'quotes'");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/result"), [0, 1, 255]).unwrap();

        let staged = download(
            &SshClient::local(),
            controller.path(),
            &source,
            &roots(&runner),
        )
        .unwrap();
        assert_eq!(
            fs::read(staged.path().join("nested/result")).unwrap(),
            [0, 1, 255]
        );
        let scratch = staged.path().parent().unwrap().to_owned();
        drop(staged);
        assert!(!scratch.exists());
    }

    #[test]
    fn oversized_sparse_file_is_rejected_before_staging() {
        let runner = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        let source = runner.path().join("large-output");
        File::create(&source)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();

        let error = download(
            &SshClient::local(),
            controller.path(),
            &source,
            &roots(&runner),
        )
        .err()
        .expect("oversize file must not be copied")
        .to_string();
        assert!(error.contains("large-output"), "{error}");
        assert!(
            error.contains(&format!("{} bytes", MAX_BYTES + 1)),
            "{error}"
        );
        assert_eq!(fs::read_dir(controller.path()).unwrap().count(), 0);
    }

    #[test]
    fn excessive_entry_count_is_rejected_before_staging() {
        let runner = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        for entry in 0..MAX_ENTRIES {
            File::create(runner.path().join(entry.to_string())).unwrap();
        }
        let error = download(
            &SshClient::local(),
            controller.path(),
            runner.path(),
            &roots(&runner),
        )
        .err()
        .expect("oversize tree must not be copied")
        .to_string();
        assert!(
            error.contains(&format!("{} entries", MAX_ENTRIES + 1)),
            "{error}"
        );
        assert_eq!(fs::read_dir(controller.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn stalled_transfer_is_reaped_on_timeout_or_caller_stop() {
        for cancel in [false, true] {
            check_stalled_transfer(cancel);
        }
    }

    #[cfg(unix)]
    fn check_stalled_transfer(cancel: bool) {
        let runner = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        let source = runner.path().join("result");
        fs::write(&source, b"data").unwrap();
        // A command-local PATH override avoids modifying the test process.
        let bin = runner.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let tar = bin.join("tar");
        let pid_file = runner.path().join("transfer.pid");
        fs::write(
            &tar,
            format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > {}\nprintf partial\nexec sleep 30\n",
                posix_quote_arg(&pid_file.to_string_lossy())
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tar, fs::Permissions::from_mode(0o700)).unwrap();
        let mut client = SshClient::local();
        client
            .env
            .insert("PATH".into(), format!("{}:$PATH", bin.display()));
        let error = foreground_wait::with_foreground_wait(Default::default(), || {
            std::thread::scope(|threads| {
                let timeout = if cancel {
                    let scope = foreground_wait::current().unwrap();
                    let pid_file = &pid_file;
                    threads.spawn(move || {
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !pid_file.exists() && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        scope.request_stop(foreground_wait::WaitStop::Signal(libc::SIGTERM));
                    });
                    Duration::from_secs(10)
                } else {
                    Duration::from_secs(2)
                };
                download_in_scope(
                    &client,
                    controller.path(),
                    &source,
                    &roots(&runner),
                    timeout,
                )
            })
        })
        .err()
        .expect("stalled transfer must fail")
        .to_string();
        let expected = if cancel {
            "interrupted by caller"
        } else {
            "deadline"
        };
        assert!(error.contains(expected), "{error}");
        let pid = fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert!(!homeboy_engine_primitives::command::process_is_running(pid));
        assert_eq!(
            fs::read_dir(controller.path().join("runner-exec-attach"))
                .unwrap()
                .count(),
            0
        );
    }
}
