use homeboy_core::error::posix_quote_arg;
use homeboy_engine_primitives::content_hash;
use std::fs;
use std::io::{Read, Write};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use sha2::Digest;

use homeboy_core::defaults::{caller_data_limit_bytes, CALLER_DATA_LIMIT_SETTING};
use homeboy_core::error::{Error, ErrorCode, Result};
use homeboy_core::server::{self, CommandObservation, CommandOutput, SshClient};
use homeboy_lab_contract::lab::transport_failure::provider_evidence_io_error;

use super::session::{RunnerSession, RunnerStatusReport};
use super::{Runner, RunnerKind};

const FILE_TRANSFER_TRANSPORT: &str = "direct_ssh";
const PRIVATE_UPLOAD_BACKOFF: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunnerSessionHandle {
    pub(crate) session: RunnerSession,
    endpoint_url: String,
}

impl RunnerSessionHandle {
    fn new(session: RunnerSession, endpoint_url: String) -> Self {
        Self {
            session,
            endpoint_url,
        }
    }

    pub(crate) fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }
}

/// How a runner executes a command. This is both the transport selected for
/// a run and the `mode` recorded on its output.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunnerTransport {
    Daemon,
    Local,
    DiagnosticSsh,
}

impl RunnerTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            RunnerTransport::Daemon => "daemon",
            RunnerTransport::Local => "local",
            RunnerTransport::DiagnosticSsh => "diagnostic_ssh",
        }
    }
}

/// Lab runner file transfer is direct SSH to the runner's configured
/// `server_id`; a connected daemon session does not change it. The host
/// daemon runner shares this machine's filesystem, so its transfers are local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunnerFileTransferCapability {
    DirectSsh {
        server_id: String,
    },
    CoLocated,
    Unsupported {
        transport: &'static str,
        reason: &'static str,
    },
}

/// Controller-side file operations against a remote Lab runner over SSH.
pub(crate) struct RunnerFileTransfer {
    runner_id: String,
    server_id: Option<String>,
    client: SshClient,
    transport: &'static str,
}

/// What a runner path holds, as observed through [`RunnerFileTransfer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunnerPathKind {
    File,
    Directory,
}

impl RunnerFileTransferCapability {
    pub(crate) fn for_runner(runner: &Runner) -> RunnerFileTransferCapability {
        if crate::host_runner::is_host(runner) {
            return RunnerFileTransferCapability::CoLocated;
        }
        match (&runner.kind, &runner.server_id) {
            (RunnerKind::Ssh, Some(server_id)) => RunnerFileTransferCapability::DirectSsh {
                server_id: server_id.clone(),
            },
            (RunnerKind::Ssh, None) => RunnerFileTransferCapability::Unsupported {
                transport: "ssh",
                reason:
                    "Lab runner file transfer uses direct SSH and no SSH server_id is configured",
            },
            (RunnerKind::Local, _) => RunnerFileTransferCapability::Unsupported {
                transport: "local",
                reason: "Lab runner file transfer requires a remote runner transport",
            },
        }
    }
}

impl RunnerFileTransfer {
    pub(crate) fn for_runner(runner: &Runner) -> Result<RunnerFileTransfer> {
        let (mut client, server_id, transport) =
            match RunnerFileTransferCapability::for_runner(runner) {
                RunnerFileTransferCapability::DirectSsh { server_id } => (
                    SshClient::from_server(&server::load(&server_id)?, &server_id)?,
                    Some(server_id),
                    FILE_TRANSFER_TRANSPORT,
                ),
                RunnerFileTransferCapability::CoLocated => (SshClient::local(), None, "co_located"),
                RunnerFileTransferCapability::Unsupported { transport, reason } => {
                    return Err(unsupported_file_transfer_error(
                        &runner.id, transport, reason,
                    ));
                }
            };
        client.env.extend(runner.env.clone());
        Ok(RunnerFileTransfer {
            runner_id: runner.id.clone(),
            server_id,
            client,
            transport,
        })
    }

    pub(crate) fn client(&self) -> &SshClient {
        &self.client
    }

    pub(crate) fn ensure_directory(&self, remote_dir: &str) -> Result<()> {
        let mkdir = self
            .client
            .execute(&format!("mkdir -p {}", posix_quote_arg(remote_dir)));
        if !mkdir.success {
            return Err(self.operation_error("mkdir", remote_dir, &mkdir));
        }
        Ok(())
    }

    pub(crate) fn ensure_private_directory(&self, remote_dir: &str) -> Result<()> {
        let command = format!(
            "umask 077; dir={}; mkdir -p -- \"$dir\" && test ! -L \"$dir\" && test -O \"$dir\" && mode=$(stat -c %a -- \"$dir\" 2>/dev/null || stat -f %Lp \"$dir\") && test \"$mode\" = 700",
            posix_quote_arg(remote_dir),
        );
        let result = self.client.execute(&command);
        if !result.success {
            return Err(self.operation_error("private mkdir", remote_dir, &result));
        }
        Ok(())
    }

    /// Upload a file and verify the remote copy's SHA-256 and size match the
    /// local bytes before reporting success. A mismatched copy is removed.
    pub(crate) fn upload_file(&self, local_path: &str, remote_path: &str) -> Result<()> {
        let (expected_sha256, expected_size) = local_file_digest(local_path)?;
        let upload = self.client.upload_file(local_path, remote_path);
        if !upload.success {
            return Err(self.operation_error("upload", remote_path, &upload));
        }
        let verify = self.client.execute(&remote_digest_check(
            remote_path,
            &expected_sha256,
            expected_size,
        ));
        if !verify.success {
            let _ = self
                .client
                .execute(&format!("rm -f {}", posix_quote_arg(remote_path)));
            return Err(self.operation_error("upload verify", remote_path, &verify));
        }
        Ok(())
    }

    /// Publish a private file only after its content hash and owner-only mode
    /// are established. The verified bytes are snapshotted before transfer and
    /// the temporary file is never visible at the final path.
    pub(crate) fn upload_private_file_atomic(
        &self,
        local_path: &str,
        remote_path: &str,
        expected_sha256: &str,
    ) -> Result<()> {
        let content =
            private_file_bytes_with_expected_digest(local_path, expected_sha256, remote_path)?;
        let snapshot = private_bytes_snapshot(&content)?;
        self.publish_private_snapshot(
            snapshot.path(),
            remote_path,
            expected_sha256,
            content.len() as u64,
            "private upload",
            "private publish",
        )
    }

    /// Stage and verify all private arguments on one connection before publishing any.
    pub(crate) fn upload_private_files_atomic(
        &self,
        files: &[&crate::lab_args::LabAtFileSpec],
    ) -> std::result::Result<(), (usize, Error)> {
        let mut input = Vec::new();
        let mut metadata = Vec::new();
        for (index, spec) in files.iter().enumerate() {
            let content = private_file_bytes_with_expected_digest(
                &spec.local_path.display().to_string(),
                &spec.content_sha256,
                &spec.remote_path,
            )
            .map_err(|error| (index, error))?;
            metadata.push((&spec.remote_path, &spec.content_sha256, content.len()));
            input.extend(content);
        }
        let metadata = json!(metadata);
        let command = format!(
            "exec python3 -I -c {} {}",
            posix_quote_arg(include_str!("transport/private_files.py")),
            posix_quote_arg(&metadata.to_string())
        );
        self.retry_private_upload(&files[0].remote_path, "private upload", || {
            self.client.execute_with_input_and_timeout(
                &command,
                &input,
                crate::gate_transport::GATE_INPUT_TRANSFER_TIMEOUT,
            )
        })
        .map(|_| ())
        .map_err(|error| (0, error))
    }

    /// Transfer a declared evidence blob from one verified, bounded snapshot.
    pub(crate) fn upload_private_evidence_atomic(
        &self,
        local_path: &str,
        remote_path: &str,
        expected_sha256: &str,
        expected_size: u64,
    ) -> Result<()> {
        let snapshot = private_evidence_snapshot(local_path, expected_sha256, expected_size)?;
        self.publish_private_snapshot(
            snapshot.path(),
            remote_path,
            expected_sha256,
            expected_size,
            "private evidence upload",
            "private evidence publish",
        )
    }

    pub(crate) fn gate_input_store_hit(&self, remote: &str, digest: &str, directory: bool) -> bool {
        let script = gate_input_script(remote, digest, directory, false);
        self.client
            .execute_with_timeout(&script, crate::gate_transport::GATE_INPUT_TRANSFER_TIMEOUT)
            .success
    }

    #[cfg(unix)]
    pub(crate) fn publish_gate_input(
        &self,
        local: &std::path::Path,
        remote: &str,
        digest: &str,
        directory: bool,
    ) -> Result<bool> {
        let script = gate_input_script(remote, digest, directory, true);
        crate::workspace::pipe(
            |writer| {
                let mut archive = tar::Builder::new(writer);
                archive.follow_symlinks(false);
                let result = if directory {
                    archive.append_dir_all("input", local)
                } else {
                    archive.append_path_with_name(local, "input")
                };
                result.and_then(|()| archive.finish()).map_err(|error| {
                    Error::from_io_error(&error, Some("archive gate input".into()))
                })
            },
            |reader| {
                let output = self.client.execute_with_stream_and_timeout(
                    &script,
                    reader,
                    crate::gate_transport::GATE_INPUT_TRANSFER_TIMEOUT,
                );
                if !output.success {
                    return Err(self.operation_error("publish gate input", remote, &output));
                }
                Ok(output.stdout.trim() == "hit")
            },
        )
    }

    fn publish_private_snapshot(
        &self,
        snapshot: &std::path::Path,
        remote_path: &str,
        expected_sha256: &str,
        expected_size: u64,
        upload_operation: &str,
        publish_operation: &str,
    ) -> Result<()> {
        let snapshot = snapshot.to_str().ok_or_else(|| {
            Error::internal_unexpected(format!(
                "private snapshot path is not UTF-8: {}",
                snapshot.display()
            ))
        })?;
        let (temp_path, attempts) =
            self.stage_private_snapshot(remote_path, upload_operation, |temp_path| {
                self.client.upload_file_private_once(snapshot, temp_path)
            })?;
        let publish = self.client.execute(&format!(
            "{} && chmod 600 {} && mv -f {} {}",
            remote_digest_check(&temp_path, expected_sha256, expected_size),
            posix_quote_arg(&temp_path),
            posix_quote_arg(&temp_path),
            posix_quote_arg(remote_path),
        ));
        if !publish.success {
            self.remove_private_temp(&temp_path);
            let mut error = self.operation_error(publish_operation, remote_path, &publish);
            error.details["attempts"] = json!(attempts);
            return Err(error);
        }
        Ok(())
    }

    fn stage_private_snapshot(
        &self,
        remote_path: &str,
        operation: &str,
        mut upload: impl FnMut(&str) -> CommandOutput,
    ) -> Result<(String, usize)> {
        // Keep the remote POSIX directory prefix for the atomic rename, but
        // don't carry the destination basename into the temporary name.
        let directory_prefix = remote_path
            .rfind('/')
            .map_or("", |end| &remote_path[..=end]);
        let mut temp_path = String::new();
        let attempts = self.retry_private_upload(remote_path, operation, || {
            temp_path = format!("{directory_prefix}.homeboy-{}.tmp", uuid::Uuid::new_v4());
            let output = upload(&temp_path);
            // Cleanup is best-effort if the runner is unreachable. Never reuse
            // the path: an interrupted upload may still be writing to it.
            if !private_upload_succeeded(&output) {
                self.remove_private_temp(&temp_path);
            }
            output
        })?;
        Ok((temp_path, attempts))
    }

    fn retry_private_upload(
        &self,
        remote_path: &str,
        operation: &str,
        mut upload: impl FnMut() -> CommandOutput,
    ) -> Result<usize> {
        for (index, delay) in PRIVATE_UPLOAD_BACKOFF
            .into_iter()
            .map(Some)
            .chain([None])
            .enumerate()
        {
            let output = upload();
            let attempts = index + 1;
            if private_upload_succeeded(&output) {
                return Ok(attempts);
            }
            if let Some(delay) = delay.filter(|_| retryable_private_upload(&output)) {
                std::thread::sleep(delay);
            } else {
                let mut error = self.operation_error(operation, remote_path, &output);
                error.details["attempts"] = json!(attempts);
                return Err(error);
            }
        }
        unreachable!("the last upload attempt always returns")
    }

    fn remove_private_temp(&self, temp_path: &str) {
        let _ = self
            .client
            .execute(&format!("rm -f -- {}", posix_quote_arg(temp_path)));
    }

    pub(crate) fn download_file(&self, remote_path: &str, local_path: &str) -> Result<()> {
        let download = self.client.download_file(remote_path, local_path);
        if !download.success {
            return Err(self.operation_error("download", remote_path, &download));
        }
        Ok(())
    }

    /// Recursively copy `remote_source` (a path or remote glob) into the local
    /// `local_destination` directory with `scp -r` semantics.
    pub(crate) fn download_recursive(
        &self,
        remote_source: &str,
        local_destination: &str,
    ) -> Result<()> {
        let Some(server_id) = self.server_id.as_deref() else {
            return Err(file_transfer_operation_error(
                &self.runner_id,
                "recursive download",
                remote_source,
                "recursive download requires a direct SSH runner",
                self.transport,
                None,
            ));
        };
        let (output, exit_code) = server::transfer::transfer(&server::transfer::TransferConfig {
            source: format!("{server_id}:{remote_source}"),
            destination: local_destination.to_string(),
            recursive: true,
            directory_contents: false,
            compress: true,
            dry_run: false,
            exclude: Vec::new(),
        })?;
        if exit_code != 0 || !output.success {
            return Err(file_transfer_operation_error(
                &self.runner_id,
                "recursive download",
                remote_source,
                output.error.as_deref().unwrap_or_default(),
                self.transport,
                output
                    .command_status
                    .map(|status| (status.exit_code, status.timed_out, status.observation)),
            ));
        }
        Ok(())
    }

    /// Whether `remote_path` is a file, a directory, or neither.
    pub(crate) fn path_kind(&self, remote_path: &str) -> Option<RunnerPathKind> {
        let quoted = posix_quote_arg(remote_path);
        if self.client.execute(&format!("test -d {quoted}")).success {
            Some(RunnerPathKind::Directory)
        } else if self.client.execute(&format!("test -f {quoted}")).success {
            Some(RunnerPathKind::File)
        } else {
            None
        }
    }

    fn operation_error(&self, operation: &str, remote_path: &str, output: &CommandOutput) -> Error {
        file_transfer_operation_error(
            &self.runner_id,
            operation,
            remote_path,
            &output.stderr,
            self.transport,
            Some((output.exit_code, output.timed_out, output.observation)),
        )
    }
}

// Use the same digest lock as the gate process and the local sweeper. An
// SSH process owns it for the entire stage/publish mutation, including tar.
fn gate_input_script(remote: &str, digest: &str, directory: bool, publish: bool) -> String {
    let action = if publish {
        r#"if hit; then cat >/dev/null; echo hit; exit 0; fi
stage=$(mktemp -d "$parent/.staging-XXXXXXXX")
tar -xf - -C "$stage"
verify "$stage/input"
# A corrupt old copy must not be merged with the verified replacement.
rm -f -- "$p.complete"
if [ -e "$p" ] || [ -L "$p" ]; then
    # Moving a read-only directory between parents can require write access
    # to update its parent link. Only do this under the exclusive lease.
    if [ ! -L "$p" ] && [ -d "$p" ]; then chmod u+w -- "$p"; fi
    mv -- "$p" "$stage/discarded"
fi
if [ -d "$stage/input" ]; then chmod u+w -- "$stage/input"; fi
mv -- "$stage/input" "$p"
chmod -R a-w -- "$p"
stamp
if [ -e "$stage/discarded" ] || [ -L "$stage/discarded" ]; then
    mv -- "$stage" "$bucket/~expired-${stage##*.staging-}"
else
    rmdir -- "$stage"
fi
"#
    } else {
        "hit"
    };
    format!(
        r#"set -eu
umask 077
p={path}
parent=${{p%/*}}
bucket=${{parent%/*}}
lock="$bucket/.locks/${{parent##*/}}"
mkdir -p -- "$bucket/.locks"
[ ! -L "$lock" ] || exit 1
[ ! -e "$lock" ] || [ -f "$lock" ] || exit 1
exec 9<>"$lock"
flock -w 60 {mode} 9
hash() {{ (sha256sum < "$1" 2>/dev/null || shasum -a 256 < "$1") | awk '{{print $1}}'; }}
verify() (
    [ ! -L "$1" ] || exit 1
    if [ {directory} = no ]; then
        [ -f "$1" ] && [ "$(hash "$1")" = {digest} ]
    else
        set -e
        cd -- "$1" || exit 1
        [ -z "$(find . ! -type f ! -type d -print)" ] || exit 1
        got=$(find . -type f -print | LC_ALL=C sort | while IFS= read -r f; do
            sum=$(hash "$f")
            size=$(wc -c < "$f" | tr -d '[:space:]')
            printf '%s\nsha256:%s\n%s\000' "${{f#./}}" "$sum" "$size"
        done | (sha256sum 2>/dev/null || shasum -a 256) | awk '{{print $1}}')
        [ "$got" = {digest} ]
    fi
)
stamp() {{
    mark=$(mktemp "$parent/.staging-XXXXXXXX") && mv -f -- "$mark" "$p.complete"
}}
hit() {{ [ ! -L "$parent" ] && [ -f "$p.complete" ] && verify "$p" && stamp; }}
{setup}
{action}"#,
        path = posix_quote_arg(remote),
        mode = if publish { "-x" } else { "-s" },
        directory = if directory { "yes" } else { "no" },
        digest = posix_quote_arg(digest.strip_prefix("sha256:").unwrap_or(digest)),
        setup = if publish {
            "[ ! -L \"$parent\" ]; mkdir -p -- \"$parent\""
        } else {
            ""
        },
    )
}

fn private_upload_succeeded(output: &CommandOutput) -> bool {
    output.success && !output.timed_out && output.observation == CommandObservation::Complete
}

fn retryable_private_upload(output: &CommandOutput) -> bool {
    output.timed_out
        || output.observation != CommandObservation::Complete
        || output.stderr.trim().is_empty()
        || server::is_transient_ssh_error(output)
}

/// Remote shell check that `path` holds exactly `size` bytes hashing to
/// `sha256`.
fn remote_digest_check(path: &str, sha256: &str, size: u64) -> String {
    let path = posix_quote_arg(path);
    format!(
        "test \"$( (sha256sum {path} 2>/dev/null || shasum -a 256 {path}) | awk '{{print $1}}')\" = {} && test \"$(wc -c < {path})\" -eq {size}",
        posix_quote_arg(sha256),
    )
}

fn local_file_digest(local_path: &str) -> Result<(String, u64)> {
    let mut input = fs::File::open(local_path)
        .map_err(|err| Error::internal_io(err.to_string(), Some(format!("open {local_path}"))))?;
    let mut digest = homeboy_engine_primitives::content_hash::Sha256::default();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer).map_err(|err| {
            Error::internal_io(err.to_string(), Some(format!("read {local_path}")))
        })?;
        if read == 0 {
            break;
        }
        total += read as u64;
        digest.update(&buffer[..read]);
    }
    Ok((format!("{:x}", digest.finalize()), total))
}

fn private_bytes_snapshot(content: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut snapshot = crate::staging_temp::file().map_err(|err| {
        Error::internal_io(err.to_string(), Some("create private snapshot".into()))
    })?;
    snapshot
        .write_all(content)
        .and_then(|()| snapshot.as_file().sync_all())
        .map_err(|err| {
            Error::internal_io(err.to_string(), Some("write private snapshot".into()))
        })?;
    Ok(snapshot)
}

fn private_evidence_snapshot(
    local_path: &str,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<tempfile::NamedTempFile> {
    let limit = caller_data_limit_bytes();
    if expected_size > limit {
        return Err(Error::validation_invalid_argument(
            "provider_evidence",
            format!("declared evidence exceeds the {limit}-byte transport limit ({CALLER_DATA_LIMIT_SETTING})"),
            Some(local_path.to_string()),
            None,
        ));
    }
    private_bounded_snapshot(local_path, expected_sha256, expected_size)
}

fn private_bounded_snapshot(
    local_path: &str,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<tempfile::NamedTempFile> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut input = options.open(local_path).map_err(|error| {
        provider_evidence_io_error(error, format!("open provider evidence {local_path}"))
    })?;
    let metadata = input.metadata().map_err(|error| {
        provider_evidence_io_error(error, format!("inspect provider evidence {local_path}"))
    })?;
    if !metadata.is_file() || metadata.len() != expected_size {
        return Err(Error::validation_invalid_argument(
            "provider_evidence",
            "declared evidence size no longer matches its projection",
            Some(local_path.to_string()),
            None,
        ));
    }
    let mut snapshot = crate::staging_temp::file().map_err(|error| {
        provider_evidence_io_error(error, "create evidence snapshot".to_string())
    })?;
    let mut digest = homeboy_engine_primitives::content_hash::Sha256::default();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer).map_err(|error| {
            provider_evidence_io_error(error, format!("read provider evidence {local_path}"))
        })?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > expected_size {
            return Err(Error::validation_invalid_argument(
                "provider_evidence",
                "declared evidence grew after projection",
                Some(local_path.to_string()),
                None,
            ));
        }
        snapshot.write_all(&buffer[..read]).map_err(|error| {
            provider_evidence_io_error(error, "write evidence snapshot".to_string())
        })?;
        sha2::Digest::update(&mut digest, &buffer[..read]);
    }
    if total != expected_size || format!("{:x}", sha2::Digest::finalize(digest)) != expected_sha256
    {
        return Err(Error::validation_invalid_argument(
            "provider_evidence",
            "declared evidence no longer matches its digest or size",
            Some(local_path.to_string()),
            None,
        ));
    }
    snapshot
        .as_file()
        .sync_all()
        .map_err(|error| provider_evidence_io_error(error, "sync evidence snapshot".to_string()))?;
    Ok(snapshot)
}

fn private_file_bytes_with_expected_digest(
    local_path: &str,
    expected_sha256: &str,
    remote_path: &str,
) -> Result<Vec<u8>> {
    let content = fs::read(local_path)
        .map_err(|err| Error::internal_io(err.to_string(), Some(format!("read {local_path}"))))?;
    let actual_sha256 = content_hash::sha256_hex(&content);
    if actual_sha256 != expected_sha256 {
        return Err(Error::validation_invalid_argument(
            "provider_evidence",
            "private runner file content does not match its declared SHA-256",
            Some(remote_path.to_string()),
            None,
        ));
    }
    Ok(content)
}

#[cfg(test)]
mod content_addressed_evidence_tests {
    use super::*;

    #[test]
    fn rejects_mutated_content_addressed_evidence_before_lab_handoff() {
        let temp = tempfile::NamedTempFile::new().expect("temporary evidence");
        std::fs::write(temp.path(), b"mutated").expect("write mutated evidence");

        let error = private_file_bytes_with_expected_digest(
            temp.path().to_str().expect("path"),
            "5e5d4d3f5d16a48a9d0e8c306cea55f2472d6f6d94393ee9347f0af3545831a6",
            "/runner/workspace-homeboy-artifacts/provider-evidence/files/abc/input",
        )
        .expect_err("digest mismatch blocks transfer");
        assert_eq!(error.details["field"], "provider_evidence");
        assert!(error
            .message
            .contains("does not match its declared SHA-256"));
    }

    #[test]
    fn rejects_evidence_that_grew_after_its_projection() {
        let temp = tempfile::NamedTempFile::new().expect("temporary evidence");
        std::fs::write(temp.path(), b"declared").expect("write declared evidence");
        std::fs::write(temp.path(), b"declared and grown").expect("grow projected evidence");

        let error = private_evidence_snapshot(
            temp.path().to_str().expect("path"),
            "d7914fe546b68468821c0e51f92b7c6d1a7a5c83ef67f5009e8604f4f408d53d",
            8,
        )
        .expect_err("post-projection growth is rejected");
        assert_eq!(error.details["field"], "provider_evidence");
        assert!(error.message.contains("size no longer matches"));
    }

    #[test]
    fn snapshot_remains_the_verified_bytes_when_the_source_path_is_replaced_before_upload() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("fixture.bin");
        std::fs::write(&source, b"verified bytes").expect("write source");
        let snapshot = private_evidence_snapshot(
            source.to_str().expect("path"),
            &content_hash::sha256_hex(b"verified bytes"),
            14,
        )
        .expect("snapshot verified bytes");
        std::fs::remove_file(&source).expect("remove source");
        std::fs::write(&source, b"replacement bytes").expect("replace source path");
        assert_eq!(
            std::fs::read(snapshot.path()).expect("read snapshot"),
            b"verified bytes"
        );
    }

    #[test]
    fn streams_a_64_mib_file_through_a_fixed_buffer() {
        let temp = tempfile::NamedTempFile::new().expect("temporary evidence");
        let chunk = [0x5au8; 64 * 1024];
        let mut file = std::fs::File::create(temp.path()).expect("create boundary fixture");
        let mut hasher = sha2::Sha256::new();
        for _ in 0..1024 {
            file.write_all(&chunk).expect("write boundary chunk");
            hasher.update(chunk);
        }
        file.sync_all().expect("sync boundary fixture");
        let digest = format!("{:x}", hasher.finalize());
        let snapshot = private_evidence_snapshot(
            temp.path().to_str().expect("path"),
            &digest,
            64 * 1024 * 1024,
        )
        .expect("64 MiB evidence is admitted");
        assert_eq!(
            snapshot
                .as_file()
                .metadata()
                .expect("snapshot metadata")
                .len(),
            64 * 1024 * 1024
        );
    }
}

/// The connected daemon session a [`RunnerTransport::Daemon`] run targets.
pub(crate) fn connected_daemon_session(
    status: Option<&RunnerStatusReport>,
) -> Option<RunnerSessionHandle> {
    let status = status.filter(|status| status.connected)?;
    let session = status.session.as_ref()?;
    let local_url = session.local_url.as_ref()?;
    Some(RunnerSessionHandle::new(session.clone(), local_url.clone()))
}

/// Select how `runner` executes; `None` means no transport is available.
pub(crate) fn select_runner_transport(
    runner: &Runner,
    status: Option<&RunnerStatusReport>,
    allow_diagnostic_ssh: bool,
) -> Option<RunnerTransport> {
    if runner.kind == RunnerKind::Ssh && allow_diagnostic_ssh {
        return Some(RunnerTransport::DiagnosticSsh);
    }
    if connected_daemon_session(status).is_some() {
        return Some(RunnerTransport::Daemon);
    }
    (runner.kind == RunnerKind::Local).then_some(RunnerTransport::Local)
}

fn unsupported_file_transfer_error(runner_id: &str, transport: &str, reason: &str) -> Error {
    Error::new(
        ErrorCode::RunnerLabTransportFailure,
        format!(
            "Lab offload runner `{runner_id}` does not support controller file transfer over `{transport}`: {reason}"
        ),
        json!({
            "runner_id": runner_id,
            "transport": transport,
            "missing_capability": "runner_file_transfer",
            "supported_transports": [FILE_TRANSFER_TRANSPORT],
        }),
    )
    .with_retryable(false)
    .with_hint("Lab @file arguments and structured-output download use direct SSH; configure an SSH runner with a server_id.".to_string())
}

fn file_transfer_operation_error(
    runner_id: &str,
    operation: &str,
    remote_path: &str,
    stderr: &str,
    transport: &str,
    status: Option<(i32, bool, CommandObservation)>,
) -> Error {
    let stderr = homeboy_core::redaction::redact_string(stderr.trim());
    let remote_path = homeboy_core::redaction::redact_string(remote_path);
    let command = match (operation, transport) {
        ("recursive download", _) => "scp",
        (_, FILE_TRANSFER_TRANSPORT) => "ssh",
        _ => "local command",
    };
    let reason = if stderr.is_empty() {
        " with no stderr".to_string()
    } else {
        format!(": {stderr}")
    };
    let command_summary = match status {
        Some((exit_code, timed_out, observation)) => {
            let observation = observation.code();
            format!("{command} exited {exit_code} (timed_out: {timed_out}, observation: {observation}){reason}")
        }
        None => format!(
            "no command result (exit_code: unavailable, timed_out: unavailable, observation: unavailable){reason}"
        ),
    };
    let summary = format!(
        "{command_summary} (Lab runner file transfer `{operation}` failed on runner `{runner_id}` for `{remote_path}`)"
    );
    Error::new(
        ErrorCode::RunnerLabTransportFailure,
        bounded_redacted_text(&summary, 512),
        json!({
            "runner_id": runner_id,
            "operation": operation,
            "remote_path": remote_path,
            "stderr": stderr,
            "exit_code": status.map(|(exit_code, _, _)| exit_code),
            "timed_out": status.map(|(_, timed_out, _)| timed_out),
            "observation": status.map(|(_, _, observation)| observation.code()),
            "transport": transport,
        }),
    )
    .with_retryable(true)
}

fn bounded_redacted_text(value: &str, limit: usize) -> String {
    homeboy_core::redaction::redact_string(value)
        .chars()
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        RunnerActiveJobState, RunnerSessionRole, RunnerSessionState, RunnerTunnelMode,
    };

    fn runner(kind: RunnerKind) -> Runner {
        Runner {
            id: "test-runner".to_string(),
            kind,
            server_id: None,
            workspace_root: None,
            settings: Default::default(),
            env: Default::default(),
            secret_env: Default::default(),
            resources: Default::default(),
            policy: Default::default(),
        }
    }

    fn status(session: RunnerSession) -> RunnerStatusReport {
        RunnerStatusReport {
            runner_id: "test-runner".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: Some(session),
            stale_daemon: None,
            configured_job_binary_build_identity: None,
            daemon_freshness: None,
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_jobs: Vec::new(),
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::NotQueried,
            active_job_source: None,
            active_job_error: None,
            recent_observation_failure: None,
            session_path: "/tmp/session.json".to_string(),
        }
    }

    fn session(mode: RunnerTunnelMode) -> RunnerSession {
        RunnerSession {
            runner_id: "test-runner".to_string(),
            mode,
            role: RunnerSessionRole::Controller,
            server_id: None,
            controller_id: None,
            broker_url: None,
            remote_daemon_address: None,
            local_port: None,
            local_url: None,
            tunnel_pid: None,
            tunnel_process_start_identity: None,
            proxy_forward: None,
            remote_daemon_pid: None,
            remote_daemon_lease_id: None,
            homeboy_version: "test".to_string(),
            homeboy_build_identity: None,
            machine_id: None,
            connected_at: "now".to_string(),
            worker_identity: None,
            worker_pid: None,
            last_seen_at: None,
        }
    }

    #[test]
    fn selects_diagnostic_ssh_before_daemon_from_connected_local_url() {
        let mut session = session(RunnerTunnelMode::DirectSsh);
        session.local_url = Some("http://127.0.0.1:1234".to_string());

        let status = status(session);
        assert_eq!(
            select_runner_transport(&runner(RunnerKind::Ssh), Some(&status), true),
            Some(RunnerTransport::DiagnosticSsh)
        );
        assert_eq!(
            select_runner_transport(&runner(RunnerKind::Ssh), Some(&status), false),
            Some(RunnerTransport::Daemon)
        );
        let handle = connected_daemon_session(Some(&status)).expect("daemon session");
        assert_eq!(handle.endpoint_url(), "http://127.0.0.1:1234");
    }

    #[test]
    fn runner_with_a_live_daemon_session_still_selects_ssh_for_files() {
        let mut runner = runner(RunnerKind::Ssh);
        runner.server_id = Some("srv".to_string());
        let mut session = session(RunnerTunnelMode::DirectSsh);
        session.local_url = Some("http://127.0.0.1:1234".to_string());
        assert_eq!(
            select_runner_transport(&runner, Some(&status(session)), false),
            Some(RunnerTransport::Daemon)
        );

        assert_eq!(
            RunnerFileTransferCapability::for_runner(&runner),
            RunnerFileTransferCapability::DirectSsh {
                server_id: "srv".to_string(),
            }
        );
    }

    #[test]
    fn ssh_runner_without_server_id_cannot_transfer_files() {
        let runner = runner(RunnerKind::Ssh);
        let error = RunnerFileTransfer::for_runner(&runner)
            .err()
            .expect("no SSH authority");

        assert_eq!(error.code, ErrorCode::RunnerLabTransportFailure);
        assert_eq!(error.retryable, Some(false));
        assert_eq!(error.details["supported_transports"], json!(["direct_ssh"]));
    }

    #[test]
    fn host_daemon_runner_stages_files_on_the_shared_filesystem() {
        // The host daemon runs on the controller's machine; staging a gate's
        // files there is a verified local copy, not an SSH transfer.
        let mut host = runner(RunnerKind::Local);
        host.id = crate::host_runner::ID.to_string();
        assert_eq!(
            RunnerFileTransferCapability::for_runner(&host),
            RunnerFileTransferCapability::CoLocated
        );
        let transfer = RunnerFileTransfer::for_runner(&host).expect("co-located transfer");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("request.json");
        std::fs::write(&source, b"{\"gate\":true}").unwrap();
        let staged = dir.path().join("runner/inputs/request.json");
        transfer
            .ensure_directory(&staged.parent().unwrap().display().to_string())
            .unwrap();
        transfer
            .upload_file(&source.display().to_string(), &staged.display().to_string())
            .unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"{\"gate\":true}");

        let builtin = runner(RunnerKind::Local);
        assert!(RunnerFileTransfer::for_runner(&builtin).is_err());
    }

    #[test]
    fn file_transfer_classifies_paths_and_downloads_files() {
        let mut host = runner(RunnerKind::Local);
        host.id = crate::host_runner::ID.to_string();
        let transfer = RunnerFileTransfer::for_runner(&host).expect("co-located transfer");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("artifact.txt");
        std::fs::write(&file, b"artifact").unwrap();
        let file = file.display().to_string();

        assert_eq!(
            transfer.path_kind(&dir.path().display().to_string()),
            Some(RunnerPathKind::Directory)
        );
        assert_eq!(transfer.path_kind(&file), Some(RunnerPathKind::File));
        assert_eq!(transfer.path_kind("/definitely/not/here"), None);

        let copy = dir.path().join("copy.txt");
        transfer
            .download_file(&file, &copy.display().to_string())
            .expect("download file");
        assert_eq!(std::fs::read(&copy).unwrap(), b"artifact");

        let error = transfer
            .download_recursive(&file, &dir.path().display().to_string())
            .expect_err("recursive download needs an SSH server");
        assert_eq!(error.code, ErrorCode::RunnerLabTransportFailure);
        assert_eq!(error.details["operation"], "recursive download");
    }

    #[cfg(unix)]
    fn local_ssh_transfer(server_id: &str) -> RunnerFileTransfer {
        server::create(
            &json!({"id": server_id, "host": "localhost", "user": "test"}).to_string(),
            false,
        )
        .unwrap();
        let mut runner = runner(RunnerKind::Ssh);
        runner.server_id = Some(server_id.to_string());
        RunnerFileTransfer::for_runner(&runner).expect("SSH file transfer")
    }

    #[cfg(unix)]
    #[test]
    fn ssh_private_directory_creation_preserves_existing_shared_permissions() {
        use std::os::unix::fs::PermissionsExt;
        crate::test_support::with_isolated_home(|_| {
            let transfer = local_ssh_transfer("private-mkdir");
            let root = tempfile::tempdir().unwrap();
            let private = root.path().join("evidence/nested");
            transfer
                .ensure_private_directory(private.to_str().unwrap())
                .expect("private SSH mkdir");
            assert_eq!(
                fs::metadata(&private).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let shared = root.path().join("shared");
            fs::create_dir(&shared).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o775)).unwrap();
            transfer
                .ensure_private_directory(shared.to_str().unwrap())
                .expect_err("shared parent refused");
            assert_eq!(
                fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
                0o775
            );
            transfer
                .ensure_directory(shared.to_str().unwrap())
                .expect("ordinary SSH mkdir");
        });
    }

    #[cfg(unix)]
    #[test]
    fn ssh_upload_verifies_remote_digest_and_size_before_success() {
        crate::test_support::with_isolated_home(|_| {
            let transfer = local_ssh_transfer("verified-upload");
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("source.bin");
            let remote = root.path().join("remote.bin");
            fs::write(&source, b"verified upload bytes").unwrap();

            transfer
                .upload_file(source.to_str().unwrap(), remote.to_str().unwrap())
                .expect("verified upload");
            assert_eq!(fs::read(&remote).unwrap(), b"verified upload bytes");

            let (sha256, size) = local_file_digest(source.to_str().unwrap()).unwrap();
            assert_eq!(size, 21);
            let check = transfer.client.execute(&remote_digest_check(
                remote.to_str().unwrap(),
                &sha256,
                size,
            ));
            assert!(check.success, "matching remote copy verifies");
            let mismatch = transfer.client.execute(&remote_digest_check(
                remote.to_str().unwrap(),
                &sha256,
                size + 1,
            ));
            assert!(!mismatch.success, "size mismatch is refused");
            let wrong_digest = transfer.client.execute(&remote_digest_check(
                remote.to_str().unwrap(),
                &"0".repeat(64),
                size,
            ));
            assert!(!wrong_digest.success, "digest mismatch is refused");
        });
    }

    #[cfg(unix)]
    #[test]
    fn ssh_private_upload_publishes_owner_only_verified_bytes() {
        use std::os::unix::fs::PermissionsExt;
        crate::test_support::with_isolated_home(|_| {
            let transfer = local_ssh_transfer("private-upload");
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("evidence.json");
            let remote = root.path().join("published.json");
            fs::write(&source, b"private evidence").unwrap();
            let sha256 = content_hash::sha256_hex(b"private evidence");

            transfer
                .upload_private_evidence_atomic(
                    source.to_str().unwrap(),
                    remote.to_str().unwrap(),
                    &sha256,
                    16,
                )
                .expect("private evidence upload");
            assert_eq!(fs::read(&remote).unwrap(), b"private evidence");
            assert_eq!(
                fs::metadata(&remote).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let leftovers = fs::read_dir(root.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count();
            assert_eq!(leftovers, 0, "temporary upload is renamed into place");
        });
    }

    fn private_upload_fixture() -> (tempfile::TempDir, RunnerFileTransfer) {
        let mut host = runner(RunnerKind::Local);
        host.id = crate::host_runner::ID.to_string();
        (
            tempfile::tempdir().unwrap(),
            RunnerFileTransfer::for_runner(&host).expect("co-located transfer"),
        )
    }

    #[test]
    fn private_evidence_upload_stages_a_250_byte_basename() {
        let (root, transfer) = private_upload_fixture();
        let basename = "a".repeat(250);
        let source = root.path().join(&basename);
        let destination = root.path().join("evidence");
        fs::create_dir(&destination).unwrap();
        let remote = destination.join(&basename);
        let content = b"private evidence";
        fs::write(&source, content).unwrap();

        transfer
            .upload_private_evidence_atomic(
                source.to_str().unwrap(),
                remote.to_str().unwrap(),
                &content_hash::sha256_hex(content),
                content.len() as u64,
            )
            .expect("a legal destination basename must stage successfully");
        assert_eq!(fs::read(&remote).unwrap(), content);
    }

    #[test]
    fn private_upload_retries_silent_failure_with_a_clean_temporary_path() {
        let (root, transfer) = private_upload_fixture();
        let remote = root.path().join("published.json");
        let snapshot = root.path().join("snapshot.json");
        fs::write(&snapshot, b"verified bytes").unwrap();
        let mut failed_path = None::<String>;

        let (staged, attempts) = transfer
            .stage_private_snapshot(remote.to_str().unwrap(), "private upload", |path| {
                if let Some(failed) = &failed_path {
                    assert_ne!(path, failed);
                    assert!(!std::path::Path::new(failed).exists());
                    transfer
                        .client
                        .upload_file_private_once(snapshot.to_str().unwrap(), path)
                } else {
                    fs::write(path, b"partial bytes").unwrap();
                    failed_path = Some(path.to_string());
                    homeboy_core::server::execute_local_command("exit 1")
                }
            })
            .expect("second upload succeeds");
        assert_eq!(attempts, 2);
        assert_eq!(fs::read(staged).unwrap(), b"verified bytes");
    }

    #[test]
    fn private_upload_exhaustion_reports_silent_failure_and_cleans_up() {
        let (root, transfer) = private_upload_fixture();
        let remote = root.path().join("published.json");
        let error = transfer
            .stage_private_snapshot(remote.to_str().unwrap(), "private upload", |path| {
                fs::write(path, b"partial bytes").unwrap();
                CommandOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    success: false,
                    exit_code: 1,
                    timed_out: false,
                    observation: CommandObservation::StdinDeliveryFailed,
                    child_resource: None,
                }
            })
            .expect_err("retry budget is exhausted");
        assert!(error.message.contains("exited 1"));
        assert!(error.message.contains("with no stderr"));
        assert!(error.message.contains("timed_out: false"));
        assert!(error.message.contains("observation: stdin_delivery_failed"));
        assert_eq!(error.details["exit_code"], 1);
        assert_eq!(error.details["timed_out"], false);
        assert_eq!(error.details["observation"], "stdin_delivery_failed");
        assert_eq!(error.details["stderr"], "");
        assert_eq!(error.details["attempts"], 3);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn direct_transfer_keeps_complete_redacted_source_facts() {
        let stderr = format!(
            "Authorization: Bearer ssh-fixture-secret; {}",
            "remote upload rejection detail ".repeat(80)
        );
        let remote_path = format!("/{}", "long-path-segment/".repeat(40));
        assert!(stderr.len() > 512);
        assert!(remote_path.len() > 512);
        assert!(stderr.contains("ssh-fixture-secret"));

        let error = file_transfer_operation_error(
            "test-runner",
            "private evidence upload",
            &remote_path,
            &stderr,
            "direct_ssh",
            Some((1, false, CommandObservation::Complete)),
        );
        let redacted_stderr = homeboy_core::redaction::redact_string(
            &error.details["stderr"]
                .as_str()
                .expect("complete stderr detail"),
        );
        let redacted_path = homeboy_core::redaction::redact_string(&remote_path);
        assert!(error.message.chars().count() <= 512);
        assert_eq!(error.details["stderr"], redacted_stderr);
        assert_eq!(error.details["remote_path"], redacted_path);

        let persisted_candidate = homeboy_lab_contract::lab::transport_failure::preacceptance_transport_error(
            "attempt-direct-private-upload",
            "test-runner",
            homeboy_lab_contract::lab::transport_failure::LabTransportOperation::DispatchCookAttempt,
            homeboy_lab_contract::lab::transport_failure::LabJobAcceptanceDisposition::NoJobAccepted,
            error,
        );
        assert_eq!(
            persisted_candidate.details["source_error"]["details"]["stderr"],
            redacted_stderr
        );
        assert_eq!(
            persisted_candidate.details["source_error"]["details"]["remote_path"],
            redacted_path
        );
        assert!(!serde_json::to_string(&persisted_candidate.details)
            .expect("serialize full SSH evidence")
            .contains("ssh-fixture-secret"));
    }

    #[test]
    fn missing_provider_evidence_retains_the_original_filesystem_cause() {
        let home = tempfile::tempdir().expect("temporary directory");
        let missing = home.path().join("missing-evidence.json");

        let error =
            private_evidence_snapshot(missing.to_str().unwrap(), "0".repeat(64).as_str(), 0)
                .expect_err("missing evidence is an actual filesystem error");

        assert_eq!(error.code, ErrorCode::InternalIoError);
        assert_eq!(
            error.details["context"],
            format!("open provider evidence {}", missing.display())
        );
        let source = std::error::Error::source(&error).expect("original I/O source");
        let source = source
            .downcast_ref::<std::io::Error>()
            .expect("source remains an io::Error");
        assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn provider_evidence_disk_full_keeps_canonical_storage_classification() {
        let error = provider_evidence_io_error(
            std::io::Error::from_raw_os_error(28),
            "write evidence snapshot".to_string(),
        );

        assert_eq!(error.code, ErrorCode::StorageExhausted);
        assert_eq!(error.retryable, Some(false));
        assert_eq!(error.details["context"], "write evidence snapshot");
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("original disk-full I/O source");
        assert_eq!(source.raw_os_error(), Some(28));
    }
}
