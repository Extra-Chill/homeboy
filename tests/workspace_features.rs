use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

// The release targets in dist-workspace.toml. Cargo can resolve them without
// an installed cross toolchain or SDK. `--target all` would mix platform edges.
const TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
];

type Features = BTreeSet<String>;
// Resolver 2 can build one package ID with two different feature sets (for
// example, libc as a host build dependency and as a target dependency).
// Flattening the sets into one union would hide differences between those builds.
type Resolution = BTreeMap<String, BTreeSet<Features>>;

fn cargo(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .args(["--offline", "--locked", "--quiet", "--color", "never"])
        .output()
        .unwrap_or_else(|error| panic!("could not run cargo {args:?}: {error}"));
    assert!(
        output.status.success(),
        "cargo {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("Cargo output should be UTF-8")
}

fn resolution(selection: &[&str], target: &str, edges: &str) -> Resolution {
    let mut args = vec!["tree", "--target", target, "--edges", edges];
    args.extend(["--prefix", "none", "--format", "{p}|{f}"]);
    args.extend(selection);
    let mut resolved = Resolution::new();
    for line in cargo(&args).lines().filter(|line| !line.is_empty()) {
        let (package, features) = line
            .split_once('|')
            .unwrap_or_else(|| panic!("unexpected cargo tree row: {line:?}"));
        let features = features.strip_suffix(" (*)").unwrap_or(features);
        let features = features
            .split(',')
            .filter(|feature| !feature.is_empty())
            .map(str::to_owned)
            .collect();
        resolved
            .entry(package.to_owned())
            .or_default()
            .insert(features);
    }
    resolved
}

#[test]
fn every_package_resolves_shared_dependencies_like_the_workspace() {
    let metadata: serde_json::Value =
        serde_json::from_str(&cargo(&["metadata", "--no-deps", "--format-version", "1"]))
            .expect("Cargo workspace metadata");
    let members: BTreeSet<_> = metadata["packages"]
        .as_array()
        .expect("workspace packages")
        .iter()
        .map(|package| package["name"].as_str().expect("workspace package name"))
        .collect();
    let mut mismatches = Vec::new();

    for target in TARGETS {
        let workspace = resolution(&["--workspace"], target, "normal,dev,build");
        for member in &members {
            let selected = resolution(&["-p", member], target, "normal,dev,build");
            for (dependency, actual) in selected {
                let name = dependency.split_whitespace().next().expect("package name");
                // Internal test-support feature activation depends on which
                // packages' tests are being built. Compare external dependencies.
                let Some(expected) = workspace.get(&dependency) else {
                    continue;
                };
                if members.contains(name) || expected == &actual {
                    continue;
                }
                for features in expected.difference(&actual) {
                    mismatches.push(format!(
                        "{target}: {member}: {dependency}: missing workspace feature set {features:?}; resolved {actual:?}"
                    ));
                }
                for features in actual.difference(expected) {
                    mismatches.push(format!(
                        "{target}: {member}: {dependency}: resolved non-workspace feature set {features:?}"
                    ));
                }
            }
        }

        let normal = resolution(&["--workspace"], target, "normal,build");
        for (package, features) in normal {
            let name = package.split_whitespace().next().expect("package name");
            if matches!(name, "homeboy-agents" | "homeboy-core") {
                assert!(
                    !features.iter().any(|set| set.contains("test-support")),
                    "{target}: {name} enables test-support in a normal build"
                );
            }
            if name == "homeboy-workspace-features" {
                assert_eq!(
                    features,
                    BTreeSet::from([Features::new()]),
                    "{target}: feature anchor must not activate in a normal build"
                );
            }
        }
        let binary = resolution(&["-p", "homeboy"], target, "normal,build");
        assert!(
            !binary
                .keys()
                .any(|package| package.starts_with("homeboy-workspace-features ")),
            "{target}: the feature anchor must not be a dependency of the shipped binary"
        );
    }

    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
