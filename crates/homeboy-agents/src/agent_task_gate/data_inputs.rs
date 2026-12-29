//! Immutable caller data shared by local and remote gates.
use super::*;
use homeboy_core::defaults::{caller_data_limit_bytes, CALLER_DATA_LIMIT_SETTING};
use homeboy_engine_primitives::content_hash::{
    directory_evidence_entry_record, directory_evidence_tree_digest, sha256_file,
};

mod retention;
use retention::{lock, stamp};
pub use retention::{
    lock_evidence, lock_evidence_staging, stamp_evidence, sweep, SweepPage, PROVIDER_EVIDENCE_STORE,
};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GateInput {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub env: String,
    #[serde(default)]
    pub digest: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub directory: bool,
}

fn io(error: std::io::Error) -> Error {
    Error::internal_io(error.to_string(), None)
}
fn invalid(message: &str) -> Error {
    Error::invalid_argument("gate_input", message)
}

fn input_size_error(limit: u64) -> Error {
    invalid(&format!(
        "input exceeds {limit} bytes ({CALLER_DATA_LIMIT_SETTING})"
    ))
}

pub fn store_root() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("HOMEBOY_GATE_INPUT_STORE") {
        return Ok(PathBuf::from(root));
    }
    Ok(homeboy_core::paths::PathRoots::from_environment()?
        .data()
        .join("gate-inputs"))
}

/// Hash every regular file, including media; reject links and special files.
pub fn inspect(path: &Path) -> Result<(String, u64, bool)> {
    fn walk(
        root: &Path,
        path: &Path,
        depth: usize,
        count: &mut usize,
        size: &mut u64,
        records: &mut Vec<(String, String, u64)>,
        limit: u64,
    ) -> Result<()> {
        *count += 1;
        if *count > 65_536 || depth > 24 {
            return Err(invalid("input exceeds entry or depth limit"));
        }
        let meta = fs::symlink_metadata(path).map_err(io)?;
        if meta.is_dir() {
            let mut children = fs::read_dir(path)
                .map_err(io)?
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(io)?;
            children.sort_by_key(|entry| entry.file_name());
            for entry in children {
                walk(root, &entry.path(), depth + 1, count, size, records, limit)?;
            }
        } else if meta.is_file() {
            *size = size
                .checked_add(meta.len())
                .filter(|size| *size <= limit)
                .ok_or_else(|| input_size_error(limit))?;
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .ok_or_else(|| invalid("input path must be UTF-8"))?
                .to_string();
            records.push((
                relative,
                format!("sha256:{}", sha256_file(path)?),
                meta.len(),
            ));
        } else {
            return Err(invalid(
                "input must contain only regular files and directories",
            ));
        }
        Ok(())
    }
    let limit = caller_data_limit_bytes();
    let meta = fs::symlink_metadata(path).map_err(io)?;
    if meta.is_file() {
        if meta.len() > limit {
            return Err(input_size_error(limit));
        }
        return Ok((format!("sha256:{}", sha256_file(path)?), meta.len(), false));
    }
    if meta.file_type().is_symlink() {
        return Err(invalid(
            "input is a symbolic link; declare its resolved target instead",
        ));
    }
    if !meta.is_dir() {
        return Err(invalid("input must be a regular file or directory"));
    }
    let mut records = Vec::new();
    walk(path, path, 0, &mut 0, &mut 0, &mut records, limit)?;
    tree_identity(records, limit)
}

/// The identity of a directory snapshot from its regular-file records
/// (relative path, `sha256:<hex>`, size).
fn tree_identity(
    mut records: Vec<(String, String, u64)>,
    limit: u64,
) -> Result<(String, u64, bool)> {
    if records.len() > 65_536 {
        return Err(invalid("input exceeds entry or depth limit"));
    }
    let mut size = 0u64;
    for (relative, _, bytes) in &records {
        if !homeboy_engine_primitives::content_hash::is_safe_evidence_relative_path(relative) {
            return Err(invalid("unsafe input path"));
        }
        size = size
            .checked_add(*bytes)
            .filter(|size| *size <= limit)
            .ok_or_else(|| input_size_error(limit))?;
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((
        directory_evidence_tree_digest(records.iter().map(|(relative, digest, bytes)| {
            directory_evidence_entry_record(relative, digest, *bytes)
        })),
        size,
        true,
    ))
}

fn copy(
    source: &Path,
    destination: &Path,
    depth: usize,
    entries: &mut usize,
    bytes: &mut u64,
    limit: u64,
) -> Result<()> {
    use std::io::Read;
    *entries += 1;
    if *entries > 65_536 || depth > 24 {
        return Err(invalid("input exceeds entry or depth limit"));
    }
    let meta = fs::symlink_metadata(source).map_err(io)?;
    if meta.is_dir() {
        fs::create_dir_all(destination).map_err(io)?;
        for entry in fs::read_dir(source).map_err(io)? {
            let entry = entry.map_err(io)?;
            copy(
                &entry.path(),
                &destination.join(entry.file_name()),
                depth + 1,
                entries,
                bytes,
                limit,
            )?;
        }
    } else if meta.is_file() {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let input = options.open(source).map_err(io)?;
        if !input.metadata().map_err(io)?.is_file() {
            return Err(invalid("input changed to a special file"));
        }
        let mut output = fs::File::create(destination).map_err(io)?;
        let remaining = limit - *bytes;
        let copied =
            std::io::copy(&mut input.take(remaining.saturating_add(1)), &mut output).map_err(io)?;
        if copied > remaining {
            return Err(input_size_error(limit));
        }
        *bytes += copied;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A fixture can contain executable scripts. Keep execute bits,
            // not set-id bits or the source's write permissions after sealing.
            let mode = output.metadata().map_err(io)?.permissions().mode();
            output
                .set_permissions(fs::Permissions::from_mode(
                    mode | (meta.permissions().mode() & 0o111),
                ))
                .map_err(io)?;
        }
    } else {
        return Err(invalid("input changed to a link or special file"));
    }
    Ok(())
}

fn seal(path: &Path) -> Result<()> {
    if path.is_dir() {
        for entry in fs::read_dir(path).map_err(io)? {
            seal(&entry.map_err(io)?.path())?;
        }
    }
    let mut permissions = fs::metadata(path).map_err(io)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).map_err(io)
}

impl GateInput {
    pub fn path_in(&self, root: &Path) -> Result<PathBuf> {
        let hex = self
            .digest
            .strip_prefix("sha256:")
            .filter(|hex| homeboy_engine_primitives::content_hash::is_sha256_hex(hex))
            .ok_or_else(|| invalid("invalid input digest"))?;
        Ok(root
            .join(if self.directory { "trees" } else { "files" })
            .join(hex)
            .join("input"))
    }
    pub fn verify(&self, path: &Path) -> Result<()> {
        self.verify_identity(inspect(path)?)
    }
    fn verify_identity(&self, identity: (String, u64, bool)) -> Result<()> {
        if identity != (self.digest.clone(), self.size_bytes, self.directory) {
            return Err(invalid("input snapshot digest mismatch"));
        }
        Ok(())
    }
    /// Keep the verified snapshot readable until the consumer finishes with it.
    pub fn open(&self, root: &Path) -> Result<(PathBuf, fs::File)> {
        let path = self.path_in(root)?;
        let lease = lock(path.parent().unwrap(), false, false)
            .map_err(io)?
            .unwrap();
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(invalid(&format!(
                    "gate input `{}` ({}) expired after being unused; supply it again with --gate-input",
                    self.id, self.digest
                )));
            }
            Err(error) => return Err(io(error)),
            Ok(_) => self.verify(&path)?,
        }
        stamp(path.parent().unwrap()).map_err(io)?;
        Ok((path, lease))
    }

    /// Returns true when an existing verified content-addressed snapshot is reused.
    pub fn materialize(&self, source: &Path, root: &Path) -> Result<bool> {
        let destination = self.path_in(root)?;
        let parent = destination.parent().unwrap();
        let shared = lock(parent, false, false).map_err(io)?.unwrap();
        if destination.exists() {
            self.verify(&destination)?;
            stamp(parent).map_err(io)?;
            return Ok(true);
        }
        drop(shared);
        let _exclusive = lock(parent, true, false).map_err(io)?.unwrap();
        if destination.exists() {
            self.verify(&destination)?;
            stamp(parent).map_err(io)?;
            return Ok(true);
        }
        fs::create_dir_all(parent).map_err(io)?;
        // A sibling can be sealed before rename, even on filesystems that
        // require write permission to move a directory across parents.
        let staged = parent.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        copy(
            source,
            &staged,
            0,
            &mut 0,
            &mut 0,
            caller_data_limit_bytes(),
        )?;
        self.verify(&staged)?;
        seal(&staged)?;
        stamp(parent).map_err(io)?;
        fs::rename(&staged, &destination).map_err(io)?;
        Ok(false)
    }
}

/// Expose a gate environment path without giving the provider a writable
/// handle to the original fixture.
pub(crate) fn snapshot_environment_path(name: &str, source: &Path) -> Result<(PathBuf, fs::File)> {
    let source = source.canonicalize().map_err(io)?;
    let (digest, size_bytes, directory) = inspect(&source)?;
    let input = GateInput {
        id: name.to_string(),
        source: String::new(),
        env: name.to_string(),
        digest,
        size_bytes,
        directory,
    };
    let root = store_root()?.join("provider-fixtures");
    input.materialize(&source, &root)?;
    input.open(&root)
}

pub fn admit(policy: &mut AgentTaskGateEnvironmentPolicy, root: &Path) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut envs = std::collections::BTreeSet::new();
    for input in &mut policy.data_inputs {
        if input.id.is_empty() || !ids.insert(input.id.clone()) {
            return Err(invalid("duplicate or empty input id"));
        }
        let valid_env = !input.env.is_empty()
            && input.env.bytes().enumerate().all(|(i, b)| {
                b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
            });
        if !valid_env
            || !envs.insert(input.env.clone())
            || policy.variables.contains_key(&input.env)
            || policy.preserve.contains_key(&input.env)
        {
            return Err(invalid("invalid, duplicate, or colliding input env"));
        }
        if input.source.is_empty() {
            input.open(root)?;
            continue;
        }
        let source = Path::new(&input.source);
        if !source.is_absolute() {
            return Err(invalid("input source must be absolute"));
        }
        // Name the declaration: an admission refusal must be actionable
        // without re-deriving which of several inputs failed.
        let (digest, size_bytes, directory) = inspect(source).map_err(|error| {
            let problem = error.details["problem"]
                .as_str()
                .unwrap_or(&error.message)
                .to_string();
            invalid(&format!(
                "input `{}` ({}): {problem}",
                input.id, input.source
            ))
        })?;
        if !input.digest.is_empty()
            && (input.digest != digest
                || input.size_bytes != size_bytes
                || input.directory != directory)
        {
            return Err(invalid("input source differs from admitted digest"));
        }
        input.digest = digest;
        input.size_bytes = size_bytes;
        input.directory = directory;
        input.materialize(source, root)?;
        input.source.clear();
    }
    Ok(())
}
