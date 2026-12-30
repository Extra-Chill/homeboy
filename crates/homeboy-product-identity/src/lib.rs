use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildIdentity {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
    pub display: String,
}

struct BuildProvenance {
    identity: BuildIdentity,
    release_build: bool,
}

static BUILD_PROVENANCE: OnceLock<BuildProvenance> = OnceLock::new();

/// Install the executable's compiled provenance before doing any other work.
/// Panics if called twice or after an identity or release-status read.
pub fn initialize_build_provenance(commit: Option<&str>, dirty: Option<&str>, release_tag: bool) {
    let provenance = BuildProvenance {
        identity: identity_from_parts(product_version(), commit, dirty),
        release_build: release_tag && dirty == Some("false"),
    };
    assert!(
        BUILD_PROVENANCE.set(provenance).is_ok(),
        "build provenance has already been initialized or read"
    );
}

fn build_provenance() -> &'static BuildProvenance {
    // Library-only callers have no executable provenance. Freeze that answer
    // on the first read so a late initializer cannot change it mid-process.
    BUILD_PROVENANCE.get_or_init(|| BuildProvenance {
        identity: identity_from_parts(product_version(), None, None),
        release_build: false,
    })
}

pub fn build_identity() -> BuildIdentity {
    build_provenance().identity.clone()
}

/// Whether this build came from a clean checkout of its exact release tag.
pub fn is_release_build() -> bool {
    build_provenance().release_build
}

pub const fn product_version() -> &'static str {
    env!("HOMEBOY_PRODUCT_VERSION")
}

fn identity_from_parts(version: &str, commit: Option<&str>, dirty: Option<&str>) -> BuildIdentity {
    let git_commit = commit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let git_dirty = dirty.and_then(|value| match value.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    });
    let display = match git_commit.as_deref() {
        Some(commit) if git_dirty == Some(true) => format!("homeboy {version}+{commit}-dirty"),
        Some(commit) => format!("homeboy {version}+{commit}"),
        None => format!("homeboy {version}"),
    };

    BuildIdentity {
        version: version.to_string(),
        git_commit,
        git_dirty,
        display,
    }
}

/// Homeboy-owned product literals that core code needs for config, paths, and
/// backward-compatible environment contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductIdentity {
    pub name: &'static str,
    pub binary_name: &'static str,
    pub config_filename: &'static str,
    pub config_dirname: &'static str,
    pub data_dirname: &'static str,
    pub env_prefix: &'static str,
    pub artifact_prefix: &'static str,
    pub run_dir_prefix: &'static str,
}

pub const PRODUCT_IDENTITY: ProductIdentity = ProductIdentity {
    name: "Homeboy",
    binary_name: "homeboy",
    config_filename: "homeboy.json",
    config_dirname: "homeboy",
    data_dirname: "homeboy",
    env_prefix: "HOMEBOY_",
    artifact_prefix: ".homeboy-",
    run_dir_prefix: "homeboy-run",
};

impl ProductIdentity {
    pub fn env_var(self, suffix: &str) -> String {
        format!("{}{}", self.env_prefix, suffix)
    }

    pub fn config_file(self, base: PathBuf) -> PathBuf {
        base.join(self.config_filename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::{Command, Output};

    #[test]
    fn a_new_commit_keeps_the_identity_crate_fresh() {
        let workspace = tempfile::tempdir().expect("create scratch workspace");
        let root = workspace.path();
        let member = root.join("crates/homeboy-product-identity");
        fs::create_dir_all(member.join("src")).expect("create member source directory");
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for file in ["Cargo.toml", "build.rs", "src/lib.rs"] {
            fs::copy(source.join(file), member.join(file)).expect("copy identity crate file");
        }
        fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "identity-freshness-fixture"
version = "1.2.3"
edition = "2021"

[lib]
path = "root.rs"

[workspace]
members = ["crates/homeboy-product-identity"]
"#,
        )
        .expect("write scratch workspace manifest");
        fs::write(root.join("root.rs"), "").expect("write empty root library");
        fs::write(root.join(".gitignore"), "/target/\n/Cargo.lock\n").expect("ignore build output");

        let git = |args: &[&str]| {
            checked_output(Command::new("git").current_dir(root).args(args));
        };
        git(&["init", "--quiet"]);
        git(&["add", "."]);
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "--no-gpg-sign",
                "--allow-empty",
                "-m",
                message,
            ]);
        };
        let build = || {
            checked_output(
                Command::new(env!("CARGO"))
                    .current_dir(root)
                    .args([
                        "build",
                        "--offline",
                        "--verbose",
                        "-p",
                        "homeboy-product-identity",
                        "--target-dir",
                        "target",
                    ])
                    .env("CARGO_TERM_COLOR", "never")
                    .env_remove("CARGO_BUILD_BUILD_DIR"),
            )
        };

        commit("initial crate");
        build();
        commit("no source change");
        let output = build();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line
                .trim_start()
                .starts_with("Fresh homeboy-product-identity v")),
            "expected Cargo to report the identity crate as fresh:\n{stderr}"
        );
    }

    fn checked_output(command: &mut Command) -> Output {
        let output = command.output().expect("run fixture command");
        assert!(
            output.status.success(),
            "{command:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    #[test]
    fn formats_source_and_archive_builds() {
        assert_eq!(
            identity_from_parts("0.286.8", Some("19a41cd5102d"), Some("true")).display,
            "homeboy 0.286.8+19a41cd5102d-dirty"
        );
        assert_eq!(
            identity_from_parts("0.286.8", None, None).display,
            "homeboy 0.286.8"
        );
        assert_eq!(
            build_identity(),
            identity_from_parts(product_version(), None, None)
        );
        assert!(!is_release_build());
    }
}
