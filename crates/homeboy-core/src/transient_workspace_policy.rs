use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransientWorkspacePolicy {
    markers: Vec<String>,
}

impl Default for TransientWorkspacePolicy {
    fn default() -> Self {
        Self {
            markers: vec!["tmp".to_string(), "Temp".to_string(), "T".to_string()],
        }
    }
}

impl TransientWorkspacePolicy {
    /// The configured policy. `HOMEBOY_TRANSIENT_WORKSPACE_MARKERS`, when it
    /// names any marker, is the complete marker set; otherwise the defaults
    /// apply.
    pub(crate) fn current() -> Self {
        let markers: Vec<String> = std::env::var("HOMEBOY_TRANSIENT_WORKSPACE_MARKERS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        if markers.is_empty() {
            Self::default()
        } else {
            Self { markers }
        }
    }

    pub(crate) fn is_transient_path(&self, path: &Path) -> bool {
        crate::paths::path_component_strings(path)
            .iter()
            .any(|segment| self.markers.iter().any(|marker| marker == segment))
    }

    pub(crate) fn stable_root_before_marker(&self, path: &Path) -> Option<PathBuf> {
        let mut root = PathBuf::new();
        for segment in crate::paths::path_component_strings(path) {
            if self.markers.iter().any(|marker| marker == &segment) {
                return if root.as_os_str().is_empty() {
                    None
                } else {
                    Some(root)
                };
            }
            root.push(segment);
        }
        None
    }
}
