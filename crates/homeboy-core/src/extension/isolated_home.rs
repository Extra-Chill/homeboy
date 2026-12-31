use std::fs;
use std::path::Path;

use homeboy_extension_contract::manifest::validate_isolated_home_paths;

use crate::{Error, Result};

/// Link extension-declared HOME-relative runtime directories from the calling
/// HOME into an isolated HOME. Skip invalid declarations, missing directories
/// and existing destinations. Return the relative paths that were linked.
pub fn link_declared_home_paths(
    host_home: &Path,
    isolated_home: &Path,
    declared: &[String],
) -> Result<Vec<String>> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut linked = Vec::new();
    for path in declared {
        if validate_isolated_home_paths(std::slice::from_ref(path)).is_err() {
            continue;
        }
        let source = host_home.join(path);
        if !source.is_dir() {
            continue;
        }
        let destination = isolated_home.join(path);
        if fs::symlink_metadata(&destination).is_ok() {
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                Error::internal_io(error.to_string(), Some(parent.display().to_string()))
            })?;
        }
        let source = source.canonicalize().map_err(|error| {
            Error::internal_io(error.to_string(), Some(source.display().to_string()))
        })?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&source, &destination).map_err(|error| {
                Error::internal_io(error.to_string(), Some(destination.display().to_string()))
            })?;
            linked.push(path.clone());
        }
        #[cfg(not(unix))]
        let _ = (&source, &destination);
    }
    Ok(linked)
}

#[cfg(all(test, unix))]
mod tests {
    use super::link_declared_home_paths;

    /// Regression for #15836: only existing, declared HOME-relative runtime
    /// directories are linked, without replacing existing destinations.
    #[test]
    fn declared_extension_home_paths_are_linked_into_isolated_home() {
        let host = tempfile::tempdir().expect("host home");
        std::fs::create_dir_all(host.path().join(".cache/homeboy/wp-codebox/source"))
            .expect("cache");
        std::fs::create_dir_all(host.path().join(".ssh")).expect("undeclared secret dir");
        let gate = tempfile::tempdir().expect("gate home");
        let declared = vec![
            ".cache/homeboy/wp-codebox".to_string(),
            ".cache/homeboy/missing".to_string(),
            "../escape".to_string(),
            "/abs".to_string(),
        ];

        let linked = link_declared_home_paths(host.path(), gate.path(), &declared).expect("link");

        assert_eq!(linked, vec![".cache/homeboy/wp-codebox".to_string()]);
        let dest = gate.path().join(".cache/homeboy/wp-codebox");
        assert!(std::fs::symlink_metadata(&dest)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(dest.join("source").is_dir());
        assert!(
            !gate.path().join(".ssh").exists(),
            "undeclared HOME state stays hidden"
        );
        assert!(!gate.path().join(".cache/homeboy/missing").exists());

        // Re-linking is a no-op rather than an error.
        assert!(
            link_declared_home_paths(host.path(), gate.path(), &declared)
                .expect("relink")
                .is_empty()
        );
    }
}
