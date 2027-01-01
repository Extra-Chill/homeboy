pub use homeboy_extension_contract::test_result::TestScopeOutput;

pub mod analyze;
pub mod baseline;
pub mod differential;
pub mod drift;
pub mod durations;
pub mod failure_digest;
pub mod parsing;
pub mod report;
pub mod run;

use crate::extension::invoke::ExtensionRunner;
use crate::extension::resolve::ExtensionExecutionContext;
use crate::extension::test::drift::{ChangeEffect, DriftOptions};
use homeboy_core::component::Component;
use homeboy_core::git::{self, ChangeSet, ChangedFile, ChangedFileState};
use homeboy_extension_contract::manifest_toolchain_config::{
    TestChangedFileExclusiveEnv, TestChangedFileRouting, TestChangedFileRoutingStrategy,
};
use homeboy_extension_contract::{
    ExtensionCapability, TestPassthroughFilter, TestPassthroughFilterStrategy,
    TestSecretEnvProjection,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use analyze::{FailureCategory, FailureCluster, TestAnalysis, TestAnalysisInput, TestFailure};
pub use baseline::{TestBaselineComparison, TestCounts};
pub use differential::{
    classify as classify_differential, classify_against_cache,
    measurement_from_terminal_test_evidence, measurement_from_test_output,
    normalize_terminal_test_evidence, render_report, resolve_baseline_revision, BaselineCache,
    BaselineCacheKey, BaselineEvidence, ComparisonBasis, DifferentialInput, DifferentialReport,
    DifferentialVerdict, MetricKind, RunOutcome, TerminalTestEvidence, TerminalTestInventoryItem,
    TerminalTestOutcome, TerminalTestOutcomeKind, TestMeasurement,
};
pub use drift::{ChangeType, DriftReport, DriftedTest, ProductionChange};
pub use durations::{
    build_test_durations, parse_duration_samples, SlowTestFinding, SlowTestPolicy,
    TestDurationSamples, TestDurations, TestUnitDuration, SLOWEST_UNITS_REPORTED,
};
pub use homeboy_extension_contract::test_results::MainTestWorkflowResult;
pub use parsing::{
    build_test_summary, parse_coverage_file, parse_failures_file, parse_test_failures_from_text,
    parse_test_results_failures_file, parse_test_results_file, parse_test_results_file_with_spec,
    parse_test_results_text, parse_test_results_text_with_spec, test_failure_summary_items,
    CoverageOutput, TestSummaryOutput,
};
pub use report::TestCommandOutput;
pub use run::{
    ensure_clean_review_checkout, finalize_test_result_after_artifact_hydration,
    run_main_test_workflow, run_self_check_test_workflow,
    run_self_check_test_workflow_with_progress, RawTestOutput, TestRunWorkflowArgs,
    TestRunWorkflowResult,
};

pub fn resolve_test_command(
    component: &Component,
) -> homeboy_core::error::Result<ExtensionExecutionContext> {
    crate::extension::resolve::resolve_execution_context(component, ExtensionCapability::Test)
}

/// Resolve only the process environment explicitly declared portable by the
/// selected test extension. Values are intentionally absent when unset.
pub struct PortableTestEnv {
    pub public_env: Vec<(String, String)>,
    pub secret_env: BTreeMap<String, String>,
}

/// Resolve the public process environment and runner-resolved secret identities
/// explicitly declared by the selected test extension.
pub fn portable_env(component: &Component) -> homeboy_core::Result<PortableTestEnv> {
    let context = resolve_test_command(component)?;
    let manifest = crate::extension::catalog::load_extension(&context.extension_id)?;
    let Some(test) = manifest.test else {
        return Ok(PortableTestEnv {
            public_env: Vec::new(),
            secret_env: BTreeMap::new(),
        });
    };
    let config = test.portable_env;
    let secret_env = test.secret_env;
    let mut names = BTreeSet::new();
    for key in config.keys {
        if std::env::var_os(&key).is_some() {
            names.insert(key);
        }
    }
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if config
            .prefixes
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            names.insert(name.into_owned());
        }
    }
    Ok(PortableTestEnv {
        public_env: names
            .into_iter()
            // Prefix declarations remain public-only even when an ambient
            // controller happens to expose a credential-shaped variable.
            .filter(|name| !looks_like_secret_env_name(name))
            .filter_map(|name| std::env::var(&name).ok().map(|value| (name, value)))
            .collect(),
        secret_env,
    })
}

fn looks_like_secret_env_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "TOKEN",
        "API_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

/// Resolve the secret identity *names* the component's test capability
/// declares, composing static `test.secret_env` with settings-conditional
/// `test.secret_env_projections` against the merged effective settings.
///
/// This is the same declaration the test runner resolves immediately before it
/// spawns the extension child, exposed so callers can validate resolvability
/// ahead of expensive work (release dependency hydration) instead of
/// discovering an unresolvable declaration as a test-gate failure. Only names
/// are produced here; no secret value is ever read.
///
/// Returns an empty list when the component runs its own `scripts.test` (the
/// extension runner, and therefore the declaration, is bypassed) or when no
/// test extension resolves.
pub fn declared_secret_env_names(component: &Component) -> homeboy_core::Result<Vec<String>> {
    if component.has_script(ExtensionCapability::Test) {
        return Ok(Vec::new());
    }

    let Ok(context) = resolve_test_command(component) else {
        return Ok(Vec::new());
    };
    let Some(test) = crate::extension::catalog::load_extension(&context.extension_id)?.test else {
        return Ok(Vec::new());
    };

    let static_names = test.secret_env.into_keys().collect::<Vec<_>>();
    let projections = test.secret_env_projections;
    if static_names.is_empty() && projections.is_empty() {
        return Ok(Vec::new());
    }

    let prepared = crate::extension::invoke::prepare_capability_run(
        &context,
        Some(component),
        None,
        &[],
        &[],
        false,
    )?;

    effective_secret_env_names(&static_names, &projections, &prepared.settings_json)
}

#[allow(clippy::too_many_arguments)]
pub fn build_test_runner(
    component: &Component,
    path_override: Option<String>,
    settings: &[(String, String)],
    settings_json: &[(String, serde_json::Value)],
    skip_lint: bool,
    coverage_enabled: bool,
    coverage_min: Option<f64>,
    changed_test_files: Option<&[String]>,
    run_dir: &homeboy_core::engine::run_dir::RunDir,
) -> homeboy_core::Result<ExtensionRunner> {
    let scope = crate::component::resolve_component_scope_at(
        component,
        crate::component::ScopeCommand::Test,
        std::path::Path::new(path_override.as_deref().unwrap_or(&component.local_path)),
    );
    let resolved = resolve_test_command(component)?;
    let extension_id = resolved.extension_id.clone();
    let test_config = crate::extension::catalog::load_extension(&extension_id)?.test;
    let (secret_env_names, secret_env_projections) = test_config
        .map(|test| {
            (
                test.secret_env.into_keys().collect::<Vec<_>>(),
                test.secret_env_projections,
            )
        })
        .unwrap_or_default();

    let mut runner = ExtensionRunner::for_context(resolved)
        .component(component.clone())
        .path_override(path_override)
        .settings(settings)
        .settings_json(settings_json)
        .with_run_dir(run_dir)
        .secret_env_names(secret_env_names)
        .test_secret_env_projections(secret_env_projections)
        .env("HOMEBOY_SCOPE_EXCLUDE", &scope.exclude.join("\n"))
        .env_if(skip_lint, "HOMEBOY_SKIP_LINT", "1")
        .env_if(coverage_enabled, "HOMEBOY_COVERAGE", "1");

    if let Some(min) = coverage_min {
        runner = runner.env("HOMEBOY_COVERAGE_MIN", &format!("{}", min));
    }

    if let Some(files) = changed_test_files {
        runner = runner.env("HOMEBOY_CHANGED_TEST_FILES", &files.join("\n"));

        if let Some(routing) = test_changed_file_routing(&extension_id)? {
            for (name, value) in build_changed_test_routing_env(component, files, &routing) {
                if name == "HOMEBOY_RUST_CHANGED_TEST_SELECTION_JSON" {
                    if let Some(selection_path) = write_rust_changed_selection(run_dir, &value) {
                        runner =
                            runner.env("HOMEBOY_RUST_CHANGED_TEST_SELECTION_FILE", &selection_path);
                    } else {
                        runner = runner
                            .env("HOMEBOY_TEST_SCOPE_KIND", "full")
                            .env(
                                "HOMEBOY_TEST_SCOPE_MESSAGE",
                                "Rust changed-test selection could not be materialized; running the full test command.",
                            );
                    }
                } else {
                    runner = runner.env(&name, &value);
                }
            }
        }
    }

    Ok(runner)
}

fn write_rust_changed_selection(
    run_dir: &homeboy_core::engine::run_dir::RunDir,
    selection: &str,
) -> Option<String> {
    if selection.len() > 1024 * 1024 {
        return None;
    }
    let path = run_dir.step_file("rust-changed-test-selection.json");
    std::fs::write(&path, selection)
        .ok()
        .map(|()| path.to_string_lossy().to_string())
}

pub(crate) fn effective_secret_env_names(
    static_names: &[String],
    projections: &[TestSecretEnvProjection],
    settings_json: &str,
) -> homeboy_core::Result<Vec<String>> {
    let settings: serde_json::Value = serde_json::from_str(settings_json).map_err(|error| {
        homeboy_core::error::Error::validation_invalid_json(
            error,
            Some("evaluate test.secret_env_projections".to_string()),
            None,
        )
    })?;
    if !settings.is_object() {
        return Err(projection_error(
            "effective component settings must be an object",
        ));
    }

    let mut names = BTreeSet::new();
    for name in static_names {
        if !names.insert(name.clone()) {
            return Err(projection_error(&format!(
                "duplicate static secret identity: {name}"
            )));
        }
    }

    for projection in projections {
        let Some(predicate) = settings_path(&settings, &projection.when.path)? else {
            continue;
        };
        let Some(predicate) = predicate.as_str() else {
            return Err(projection_error(
                "conditional predicate setting must resolve to a string",
            ));
        };
        if predicate != projection.when.equals {
            continue;
        }

        let Some(projected) = settings_path(&settings, &projection.names_path)? else {
            if projection.optional {
                continue;
            }
            return Err(projection_error("required secret identity path is absent"));
        };
        let Some(projected) = projected.as_object() else {
            return Err(projection_error(
                "secret identity path must resolve to an object of environment names",
            ));
        };
        if projected.is_empty() && !projection.optional {
            return Err(projection_error(
                "required secret identity object must not be empty",
            ));
        }
        for value in projected.values() {
            let Some(name) = value.as_str() else {
                return Err(projection_error(
                    "projected secret identities must be strings",
                ));
            };
            if !valid_env_identity(name) {
                return Err(projection_error(
                    "projected values must be ASCII uppercase environment identities",
                ));
            }
            if !names.insert(name.to_string()) {
                return Err(projection_error(&format!(
                    "duplicate or conflicting projected secret identity: {name}"
                )));
            }
        }
    }

    Ok(names.into_iter().collect())
}

fn settings_path<'a>(
    settings: &'a serde_json::Value,
    path: &[String],
) -> homeboy_core::Result<Option<&'a serde_json::Value>> {
    let mut current = settings;
    for segment in path {
        let Some(object) = current.as_object() else {
            return Err(projection_error(
                "settings path traverses a value that is not an object",
            ));
        };
        let Some(next) = object.get(segment) else {
            return Ok(None);
        };
        current = next;
    }
    Ok(Some(current))
}

fn valid_env_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch == '_' || ch.is_ascii_uppercase() || ch.is_ascii_digit())
        && value
            .chars()
            .next()
            .is_some_and(|ch| ch == '_' || ch.is_ascii_uppercase())
}

fn projection_error(message: &str) -> homeboy_core::error::Error {
    homeboy_core::error::Error::validation_invalid_argument(
        "test.secret_env_projections",
        message,
        None,
        None,
    )
}

pub fn normalize_test_passthrough_args(
    component: &Component,
    args: &[String],
) -> homeboy_core::error::Result<Vec<String>> {
    let Some(filter) = test_passthrough_filter(component)? else {
        return Ok(args.to_vec());
    };

    Ok(normalize_filter_passthrough_args(args, &filter))
}

fn test_passthrough_filter(
    component: &Component,
) -> homeboy_core::error::Result<Option<TestPassthroughFilter>> {
    let context = resolve_test_command(component)?;
    let manifest = crate::extension::catalog::load_extension(&context.extension_id)?;
    Ok(manifest
        .test
        .and_then(|test| test.passthrough_filter.clone()))
}

fn normalize_filter_passthrough_args(
    args: &[String],
    filter: &TestPassthroughFilter,
) -> Vec<String> {
    match filter.strategy {
        TestPassthroughFilterStrategy::RunnerPositional => positional_filter_args(args),
    }
}

fn positional_filter_args(args: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        if let Some(filter) = arg.strip_prefix("--filter=") {
            if !filter.is_empty() {
                normalized.push(filter.to_string());
            }
            continue;
        }

        if arg == "--filter" {
            if let Some(filter) = iter.next() {
                normalized.push(filter.clone());
            }
            continue;
        }

        normalized.push(arg.clone());
    }

    normalized
}

fn test_changed_file_routing(
    extension_id: &str,
) -> homeboy_core::error::Result<Option<TestChangedFileRouting>> {
    let manifest = crate::extension::catalog::load_extension(extension_id)?;
    Ok(manifest
        .test
        .and_then(|test| test.changed_file_routing.clone()))
}

fn build_changed_test_routing_env(
    component: &Component,
    files: &[String],
    routing: &TestChangedFileRouting,
) -> Vec<(String, String)> {
    let mut env = vec![(
        "HOMEBOY_TEST_SCOPE_STRATEGY".to_string(),
        changed_test_strategy_name(&routing.strategy).to_string(),
    )];

    match routing.strategy {
        TestChangedFileRoutingStrategy::FileArgs => {
            env.push(("HOMEBOY_TEST_SCOPE_KIND".to_string(), "args".to_string()));
            env.push(("HOMEBOY_TEST_RUNNER_ARGS".to_string(), files.join("\n")));
        }
        TestChangedFileRoutingStrategy::RustCargo => {
            env.extend(rust_cargo_changed_test_env(component, files));
        }
        TestChangedFileRoutingStrategy::ExclusiveEnv => {
            if let Some(exclusive_env) = routing.exclusive_env.as_ref() {
                env.extend(exclusive_changed_test_env(files, exclusive_env));
            }
        }
    }

    env
}

fn changed_test_strategy_name(strategy: &TestChangedFileRoutingStrategy) -> &'static str {
    match strategy {
        TestChangedFileRoutingStrategy::FileArgs => "file_args",
        TestChangedFileRoutingStrategy::RustCargo => "rust_cargo",
        TestChangedFileRoutingStrategy::ExclusiveEnv => "exclusive_env",
    }
}

fn rust_cargo_changed_test_env(component: &Component, files: &[String]) -> Vec<(String, String)> {
    let mut candidates = BTreeSet::new();
    let mut fallback_message = None;
    let mut metadata = None;

    for test_file in files {
        let Some(routing_file) = cargo_relative_test_path(component, test_file) else {
            fallback_message = Some(
                "Changed Rust test path has no owning Cargo package; running the full test command."
                    .to_string(),
            );
            continue;
        };

        // Git scopes intentionally omit deletions, but callers may provide a
        // precomputed list. A removed test cannot name a current inventory
        // identity, so it contributes no candidate rather than a stale filter.
        let file_exists = component_source_path(component).join(test_file).is_file();
        if !file_exists && routing_file.starts_with("tests/") {
            continue;
        }

        let package = owning_cargo_package(component, test_file);
        let Some(package) = package else {
            fallback_message = Some(
                "Changed Rust test path has no owning Cargo package; running the full test command."
                    .to_string(),
            );
            continue;
        };

        let test_support = is_rust_test_support_source(&routing_file);
        if test_support
            || (routing_file.starts_with("src/") && !is_test_only_rust_path(&routing_file))
        {
            let graph = metadata.get_or_insert_with(|| workspace_cargo_metadata(component));
            let targets = graph.as_ref().and_then(|graph| {
                let packages = if test_support {
                    // Shared fixtures may be used by any test in the crate;
                    // filtering to the fixture module would match none.
                    BTreeSet::from([package])
                } else {
                    workspace_reverse_dependencies(graph, &package)?
                };
                Some(workspace_test_targets(
                    graph,
                    &packages,
                    &component_source_path(component),
                ))
            });
            if let Some(targets) = targets.filter(|targets| !targets.is_empty()) {
                // Whole-target candidates (no module) use the same identity
                // shape older runner scripts already accept, so a new binary
                // stays compatible with an installed extension (#18772).
                for (package, target_kind, target, path) in targets {
                    candidates.insert((package, target_kind, target, None, path));
                }
            } else {
                fallback_message = Some(
                    "Could not resolve affected Cargo test targets; running the full test command."
                        .to_string(),
                );
            }
            continue;
        }

        let integration_targets =
            cargo_integration_test_targets(component, test_file, &routing_file);
        if !integration_targets.is_empty() {
            for (target, module) in integration_targets {
                candidates.insert((
                    package.clone(),
                    "test".to_string(),
                    target,
                    module,
                    test_file.clone(),
                ));
            }
            continue;
        }

        let mut module_path = routing_file
            .strip_prefix("src/")
            .unwrap_or(&routing_file)
            .strip_prefix("tests/")
            .unwrap_or_else(|| routing_file.strip_prefix("src/").unwrap_or(&routing_file))
            .trim_end_matches(".rs")
            .trim_end_matches("/mod")
            .to_string();

        if routing_file.starts_with("tests/") && routing_file.ends_with("_test.rs") {
            let test_module = module_path
                .rsplit('/')
                .next()
                .unwrap_or(&module_path)
                .to_string();
            let source_module = module_path.trim_end_matches("_test");
            let source_file =
                component_source_path(component).join(format!("src/{source_module}.rs"));
            let source_mod =
                component_source_path(component).join(format!("src/{source_module}/mod.rs"));

            if source_file.is_file() || source_mod.is_file() {
                module_path = format!("{source_module}::{test_module}");
            } else if routing_file.starts_with("tests/")
                && routing_file["tests/".len()..].contains('/')
            {
                fallback_message = Some(
                    "Changed files include nested tests without a direct target; running the full test command."
                        .to_string(),
                );
                continue;
            }
        } else if routing_file.starts_with("tests/") && routing_file["tests/".len()..].contains('/')
        {
            fallback_message = Some(
                "Changed files include nested tests without a direct target; running the full test command."
                    .to_string(),
            );
            continue;
        }

        // Support files affect the parent test module, not just their own
        // (test-free) module. Select the lib target when no parent is known.
        if is_inline_test_support_file(component, test_file, &routing_file) {
            let Some(target) = cargo_lib_target(component, test_file, &package) else {
                fallback_message = Some(
                    "Changed Rust inline test has no resolvable lib target; running the full test command."
                        .to_string(),
                );
                continue;
            };
            let mounted = path_attr_mounted_module_path(component, test_file, &routing_file);
            let module = mounted.unwrap_or_else(|| module_path_from_routing_file(&routing_file));
            // Nested helper directories may also contain no tests. Stop at
            // the enclosing test module rather than filtering to helpers.
            let segments = module.split("::").collect::<Vec<_>>();
            let parent = segments
                .iter()
                .rposition(|part| *part == "tests" || *part == "test")
                .map(|index| segments[..=index].join("::"));
            candidates.insert((
                package,
                "lib".to_string(),
                target,
                parent,
                test_file.clone(),
            ));
            continue;
        }

        // A test file mounted with `#[path = "..."] mod <name>;` lives at the
        // module path of whichever module declares it, not the one its file
        // name implies. Deriving the filter from the file name emits a filter
        // that matches zero tests, and the runner fails closed on "ran 0
        // tests". Resolve the real mount point before falling back to the file
        // name. (#10179)
        if let Some(mounted) = path_attr_mounted_module_path(component, test_file, &routing_file) {
            let Some(target) = cargo_lib_target(component, test_file, &package) else {
                fallback_message = Some(
                    "Changed Rust inline test has no resolvable lib target; running the full test command."
                        .to_string(),
                );
                continue;
            };
            candidates.insert((
                package,
                "lib".to_string(),
                target,
                Some(mounted),
                test_file.clone(),
            ));
            continue;
        }

        module_path = module_path.replace('/', "::");
        if !module_path.is_empty() {
            let Some(target) = cargo_lib_target(component, test_file, &package) else {
                fallback_message = Some(
                    "Changed Rust inline test has no resolvable lib target; running the full test command."
                        .to_string(),
                );
                continue;
            };

            // A derived module filter must be known to match at least one
            // test before it is used. A plain `src/**` module whose own file
            // declares no test functions (e.g. `worktree/store_ops.rs`) most
            // often keeps its tests in a sibling `tests.rs` mounted by the
            // directory's owning module (`worktree::tests`, from
            // `worktree/mod.rs`). Filtering to the source module itself would
            // match zero tests, and the runner fails closed on "ran 0 tests".
            // Route to the sibling test module when it is determinable, or
            // fall back to the full suite rather than emit a filter known to
            // match nothing. Unreadable files (already deleted, or a caller
            // supplying paths that were never checked out) keep the prior
            // file-name-derived routing rather than guess. (#14867)
            let effective_module =
                if source_file_declares_own_tests(component, test_file) == Some(false) {
                    sibling_test_module_path(component, &routing_file, &module_path)
                } else {
                    Some(module_path.clone())
                };

            let Some(effective_module) = effective_module else {
                fallback_message = Some(
                    "Changed Rust source module declares no test functions and its owning test module is not determinable; running the full test command."
                        .to_string(),
                );
                continue;
            };

            candidates.insert((
                package,
                "lib".to_string(),
                target,
                Some(effective_module),
                test_file.clone(),
            ));
        }
    }

    if let Some(message) = fallback_message {
        return vec![
            ("HOMEBOY_TEST_SCOPE_KIND".to_string(), "full".to_string()),
            ("HOMEBOY_TEST_SCOPE_MESSAGE".to_string(), message),
        ];
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    let candidates = candidates
        .into_iter()
        .map(|(package, target_kind, target, module, path)| {
            serde_json::json!({
                "package": package,
                "target_kind": target_kind,
                "target": target,
                "module": module,
                "path": path,
            })
        })
        .collect::<Vec<_>>();
    let selection = serde_json::json!({
        "schema": "homeboy/rust-changed-test-selection/v2",
        "candidates": candidates,
    });
    vec![
        (
            "HOMEBOY_TEST_SCOPE_KIND".to_string(),
            "rust_changed_union".to_string(),
        ),
        (
            "HOMEBOY_RUST_CHANGED_TEST_SELECTION_JSON".to_string(),
            selection.to_string(),
        ),
        (
            "HOMEBOY_TEST_SCOPE_MESSAGE".to_string(),
            "Scoped to the exact union of changed Rust test identities.".to_string(),
        ),
    ]
}

/// Only conventional dedicated test modules/support may retain module filters.
/// A production file containing inline tests is still production code.
fn is_test_only_rust_path(path: &str) -> bool {
    path.split('/').any(|part| {
        matches!(part, "tests" | "tests.rs")
            || part.ends_with("_test.rs")
            || part.ends_with("_tests.rs")
    })
}

fn is_rust_test_support_source(package_relative_path: &str) -> bool {
    package_relative_path.starts_with("src/")
        && package_relative_path
            .rsplit('/')
            .next()
            .is_some_and(|name| name == "test_support.rs" || name.ends_with("_test_support.rs"))
}

fn workspace_cargo_metadata(component: &Component) -> Option<serde_json::Value> {
    // --no-deps still includes every workspace member's declared dependencies,
    // including optional/dev/build and target-specific edges, without resolving
    // or downloading external crates. Path identities handle renamed dependencies.
    let output = std::process::Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(component_source_path(component))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// Every test-bearing target of the selected workspace packages, named the
/// way nextest reports suites: libraries and proc-macros as `lib`/`proc-macro`,
/// integration tests as `test`, binaries as `bin`.
fn workspace_test_targets(
    metadata: &serde_json::Value,
    packages: &BTreeSet<String>,
    root: &Path,
) -> Vec<(String, String, String, String)> {
    let mut targets = Vec::new();
    let Some(all) = metadata.get("packages").and_then(|p| p.as_array()) else {
        return targets;
    };
    for package in all {
        let Some(name) = package["name"].as_str().filter(|n| packages.contains(*n)) else {
            continue;
        };
        for target in package["targets"].as_array().into_iter().flatten() {
            if target["test"].as_bool() == Some(false) {
                continue;
            }
            let kinds = target["kind"].as_array().into_iter().flatten();
            let kinds = kinds.filter_map(|k| k.as_str()).collect::<Vec<_>>();
            let kind = if kinds.contains(&"proc-macro") {
                "proc-macro"
            } else if kinds
                .iter()
                .any(|k| matches!(*k, "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"))
            {
                "lib"
            } else if kinds.contains(&"test") {
                "test"
            } else if kinds.contains(&"bin") {
                "bin"
            } else {
                continue;
            };
            let (Some(target_name), Some(src)) =
                (target["name"].as_str(), target["src_path"].as_str())
            else {
                continue;
            };
            let src = Path::new(src);
            let path = src
                .strip_prefix(root)
                .unwrap_or(src)
                .to_string_lossy()
                .into_owned();
            targets.push((
                name.to_string(),
                kind.to_string(),
                target_name.to_string(),
                path,
            ));
        }
    }
    targets
}

fn workspace_reverse_dependencies(
    metadata: &serde_json::Value,
    changed: &str,
) -> Option<BTreeSet<String>> {
    let members = metadata.get("workspace_members")?.as_array()?;
    let packages = metadata.get("packages")?.as_array()?;
    let packages = packages
        .iter()
        .filter(|p| members.contains(&p["id"]))
        .collect::<Vec<_>>();
    if !packages.iter().any(|p| p["name"].as_str() == Some(changed)) {
        return None;
    }
    let mut selected = BTreeSet::from([changed.to_string()]);
    loop {
        let before = selected.len();
        for package in &packages {
            for dependency in package.get("dependencies")?.as_array()? {
                let Some(path) = dependency.get("path").and_then(|p| p.as_str()) else {
                    continue;
                };
                if packages.iter().any(|dep| {
                    dep["name"]
                        .as_str()
                        .is_some_and(|name| selected.contains(name))
                        && dep["manifest_path"]
                            .as_str()
                            .and_then(|p| Path::new(p).parent())
                            == Some(Path::new(path))
                }) {
                    selected.insert(package.get("name")?.as_str()?.to_string());
                }
            }
        }
        if selected.len() == before {
            return Some(selected);
        }
    }
}

/// Discover Cargo integration targets without building the workspace. Explicit
/// targets supplement auto-discovered roots and may use arbitrary entry paths.
/// A helper without tests selects the entire owning target, since its users
/// need not live in the helper's module.
fn cargo_integration_test_targets(
    component: &Component,
    test_file: &str,
    routing_file: &str,
) -> Vec<(String, Option<String>)> {
    let source = component_source_path(component).join(test_file);
    let Some(root) = source
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("Cargo.toml").is_file())
    else {
        return Vec::new();
    };
    let manifest = std::fs::read_to_string(root.join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok());
    let mut targets = BTreeMap::new();
    let autotests = manifest
        .as_ref()
        .and_then(|m| m.get("package"))
        .and_then(|p| p.get("autotests"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    if autotests {
        if let Ok(entries) = std::fs::read_dir(root.join("tests")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                    if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                        targets.insert(name.to_string(), path);
                    }
                } else if path.join("main.rs").is_file() {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        targets.insert(name.to_string(), path.join("main.rs"));
                    }
                }
            }
        }
    }
    if let Some(tests) = manifest
        .as_ref()
        .and_then(|m| m.get("test"))
        .and_then(toml::Value::as_array)
    {
        for test in tests {
            let Some(name) = test.get("name").and_then(toml::Value::as_str) else {
                continue;
            };
            let path = test
                .get("path")
                .and_then(toml::Value::as_str)
                .map(|path| root.join(path))
                .or_else(|| targets.get(name).cloned())
                .unwrap_or_else(|| root.join(format!("tests/{name}.rs")));
            targets.insert(name.to_string(), path);
        }
    }
    let changed = root.join(routing_file);
    let has_tests = source_file_declares_own_tests(component, test_file) == Some(true);
    targets
        .into_iter()
        .filter_map(|(name, entry)| {
            if !entry.is_file() {
                return None;
            }
            if changed == entry {
                return Some((name, None));
            }
            // Prefer actual declarations, including renamed #[path] mounts and
            // arbitrary filenames used as [[test]] crate roots.
            if let Some(module) = integration_module_path(&entry, &changed) {
                return Some((name, has_tests.then_some(module)));
            }
            let module_dir = if entry.file_stem().is_some_and(|s| s == "main" || s == "mod") {
                entry.parent()?.to_path_buf()
            } else {
                entry.with_extension("")
            };
            let relative = changed.strip_prefix(module_dir).ok()?;
            let module = module_path_from_routing_file(&relative.to_string_lossy());
            Some((name, (has_tests && !module.is_empty()).then_some(module)))
        })
        .collect()
}

/// Follow out-of-line module declarations from a test crate root. Root module
/// lookup is relative to its directory even for a custom entry filename.
fn integration_module_path(entry: &Path, changed: &Path) -> Option<String> {
    fn visit(
        file: &Path,
        module_dir: &Path,
        changed: &Path,
        prefix: &str,
        visited: &mut BTreeSet<PathBuf>,
    ) -> Option<String> {
        let canonical = file.canonicalize().ok()?;
        if visited.len() >= 256 || !visited.insert(canonical.clone()) {
            return None;
        }
        if changed.canonicalize().ok()? == canonical {
            return Some(prefix.to_string());
        }
        let contents = std::fs::read_to_string(file).ok()?;
        let overrides = path_attr_mod_declarations(&contents)
            .into_iter()
            .map(|(path, name)| (name, path))
            .collect::<BTreeMap<_, _>>();
        for name in contents.lines().filter_map(parse_mod_declaration_ident) {
            let child = if let Some(path) = overrides.get(&name) {
                file.parent()?.join(path)
            } else {
                let flat = module_dir.join(format!("{name}.rs"));
                if flat.is_file() {
                    flat
                } else {
                    module_dir.join(&name).join("mod.rs")
                }
            };
            let child_dir = if child.file_name().is_some_and(|name| name == "mod.rs") {
                child.parent()?.to_path_buf()
            } else {
                child.with_extension("")
            };
            let module = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}::{name}")
            };
            if let Some(found) = visit(&child, &child_dir, changed, &module, visited) {
                return Some(found);
            }
        }
        None
    }
    visit(entry, entry.parent()?, changed, "", &mut BTreeSet::new())
}

fn owning_cargo_package(component: &Component, test_file: &str) -> Option<String> {
    let component_root = component_source_path(component);
    let file_path = component_root.join(test_file);
    let mut directory = file_path.parent()?;
    loop {
        let manifest = directory.join("Cargo.toml");
        if manifest.is_file() {
            return cargo_manifest_package_name(&manifest);
        }
        directory = directory.parent()?;
        if !directory.starts_with(&component_root) {
            return None;
        }
    }
}

fn cargo_lib_target(component: &Component, test_file: &str, package: &str) -> Option<String> {
    let component_root = component_source_path(component);
    let file_path = component_root.join(test_file);
    let mut directory = file_path.parent()?;
    loop {
        if directory.join("Cargo.toml").is_file() {
            return directory
                .join("src/lib.rs")
                .is_file()
                .then(|| package.replace('-', "_"));
        }
        directory = directory.parent()?;
        if !directory.starts_with(&component_root) {
            return None;
        }
    }
}

/// Return a changed file path relative to its Cargo package.
///
/// Changed-file selection is repository-relative for workspace components, but
/// Cargo test filters are module-relative to the owning package. Component
/// relative `src/` and `tests/` paths already satisfy that contract. For other
/// paths, locate the nearest package manifest rather than treating directory
/// names above `src/` as Rust modules.
fn cargo_relative_test_path(component: &Component, test_file: &str) -> Option<String> {
    if test_file.starts_with("src/") || test_file.starts_with("tests/") {
        return Some(test_file.to_string());
    }

    let component_root = component_source_path(component);
    let file_path = component_root.join(test_file);
    let mut directory = file_path.parent()?;

    loop {
        if directory.join("Cargo.toml").is_file() {
            return file_path
                .strip_prefix(directory)
                .ok()
                .map(|path| path.to_string_lossy().replace('\\', "/"));
        }
        directory = directory.parent()?;
        if !directory.starts_with(&component_root) {
            return None;
        }
    }
}

/// Extract the `[package] name` from a `Cargo.toml`.
///
/// Returns `None` for virtual-workspace manifests (no `[package]`) or when the
/// name cannot be read; callers then fall back to an unscoped filter.
fn cargo_manifest_package_name(manifest: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(manifest).ok()?;
    let mut in_package_section = false;

    for raw in contents.lines() {
        let line = raw.trim();
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_package_section = section.trim() == "package";
            continue;
        }
        if !in_package_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            let value = rest.trim_start().strip_prefix('=')?.trim();
            let name = value.trim_matches(|c| c == '"' || c == '\'').trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }

    None
}

/// Returns `true` when `test_file` is an inline test module (lives under a
/// `tests/` directory inside `src/`) that defines no test functions and would
/// therefore produce a cargo filter matching zero tests.
///
/// Only files that exist on disk and contain no `#[test]`/`#[*::test]` attribute
/// are treated as support modules; if the file is missing or cannot be read we
/// conservatively return `false` so normal filter routing is preserved.
fn is_inline_test_support_file(component: &Component, test_file: &str, routing_file: &str) -> bool {
    // Restrict to inline test modules: `src/.../tests/....rs`. Integration
    // tests under the top-level `tests/` dir are handled separately above.
    let Some(relative) = routing_file.strip_prefix("src/") else {
        return false;
    };
    if !relative.ends_with(".rs") {
        return false;
    }
    let is_inline_test_module = relative
        .split('/')
        .any(|segment| segment == "tests" || segment == "test");
    if !is_inline_test_module {
        return false;
    }

    let path = component_source_path(component).join(test_file);
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return false;
    };

    !file_declares_test_function(&contents)
}

/// Detects whether Rust source `contents` declares at least one test function
/// via a `#[test]` or `#[<path>::test]` (e.g. `#[tokio::test]`) attribute.
///
/// Inline-test selection asks the same question, so the detection lives in
/// `drift` and both callers share it.
fn file_declares_test_function(contents: &str) -> bool {
    drift::declares_test_function(contents)
}

/// Whether a changed Rust file's own contents declare a `#[test]` (or
/// `#[<path>::test]`) function.
///
/// Returns `None` when the file cannot be read (already deleted, or a caller
/// supplied a path that was never checked out into the working tree), so
/// callers keep the prior file-name-derived routing rather than guess from a
/// file they cannot inspect.
fn source_file_declares_own_tests(component: &Component, test_file: &str) -> Option<bool> {
    let path = component_source_path(component).join(test_file);
    std::fs::read_to_string(&path)
        .ok()
        .map(|contents| file_declares_test_function(&contents))
}

/// Resolves the sibling `tests` module that owns a changed source module's
/// tests when the module itself declares none.
///
/// `worktree/store_ops.rs` (module `worktree::store_ops`) has no `#[test]`
/// functions of its own; its tests live in the sibling `worktree/tests.rs`,
/// mounted as `worktree::tests` by the directory's owning module file
/// (`worktree/mod.rs`, or the 2018-style `worktree.rs` sibling to the
/// directory). A filter for `worktree::store_ops` matches zero tests, and the
/// runner fails closed on "ran 0 tests". Route to the sibling module that
/// actually owns the tests instead.
///
/// Returns `None` when no sibling test module is determinable — no
/// `tests.rs` sibling exists, it declares no test functions itself, or
/// neither owning module file plainly mounts it as `mod tests;` (a `#[path]`
/// override on that name would point somewhere else) — so the caller falls
/// back to the full suite rather than emit a filter known to match nothing.
/// (#14867)
fn sibling_test_module_path(
    component: &Component,
    routing_file: &str,
    module_path: &str,
) -> Option<String> {
    let dir = routing_file.rsplit_once('/').map(|(dir, _)| dir)?;

    let sibling_routing = format!("{dir}/tests.rs");
    let sibling_contents =
        std::fs::read_to_string(component_source_path(component).join(&sibling_routing)).ok()?;
    if !file_declares_test_function(&sibling_contents) {
        return None;
    }

    // The directory's owning module file is `<dir>/mod.rs` in the classic
    // layout, or the 2018-style `<dir>.rs` sibling to the directory. At the
    // crate root (`dir == "src"`) it is `src/lib.rs` or `src/main.rs`
    // instead, since there is no `src.rs`.
    let mut declaring_candidates = vec![format!("{dir}/mod.rs")];
    if dir == "src" {
        declaring_candidates.push("src/lib.rs".to_string());
        declaring_candidates.push("src/main.rs".to_string());
    } else {
        declaring_candidates.push(format!("{dir}.rs"));
    }

    let mounted = declaring_candidates.iter().any(|declaring_routing| {
        std::fs::read_to_string(component_source_path(component).join(declaring_routing))
            .map(|contents| plain_mod_declared(&contents, "tests"))
            .unwrap_or(false)
    });
    if !mounted {
        return None;
    }

    let parent_module = module_path
        .rsplit_once("::")
        .map(|(parent, _)| parent)
        .unwrap_or("");
    Some(if parent_module.is_empty() {
        "tests".to_string()
    } else {
        format!("{parent_module}::tests")
    })
}

/// True when `contents` declares `mod <module_name>;` without a preceding
/// `#[path = "..."]` attribute overriding where it resolves.
///
/// A `#[path]` override on that module name means the file conventionally
/// implied by the name is not necessarily the one actually mounted there, so
/// treating a same-named sibling file as "the" module would be a guess, not
/// a determined fact.
fn plain_mod_declared(contents: &str, module_name: &str) -> bool {
    let mut path_attr_pending = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with("#[path") {
            path_attr_pending = true;
            continue;
        }
        if let Some(ident) = parse_mod_declaration_ident(trimmed) {
            let plain = ident == module_name && !path_attr_pending;
            path_attr_pending = false;
            if plain {
                return true;
            }
            continue;
        }
        if trimmed.starts_with("#[") || trimmed.starts_with("#!") {
            continue;
        }
        path_attr_pending = false;
    }
    false
}

/// Resolves the module path a test file is actually mounted at when a sibling
/// module declares it with `#[path = "..."] mod <name>;`.
///
/// `src/agent_task_service/cook_tests.rs` mounted from `cook.rs` as
/// `#[path = "cook_tests.rs"] mod tests;` lives at
/// `agent_task_service::cook::tests`, not the `agent_task_service::cook_tests`
/// its file name implies. Returns `None` when no declaring module is found, so
/// callers keep the file-name derivation.
fn path_attr_mounted_module_path(
    component: &Component,
    test_file: &str,
    routing_file: &str,
) -> Option<String> {
    let target = component_source_path(component).join(test_file);
    let target = target.canonicalize().unwrap_or(target);
    let search_dir = component_source_path(component)
        .join(test_file)
        .parent()?
        .to_path_buf();
    let routing_dir = routing_file
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");

    for entry in std::fs::read_dir(&search_dir).ok()? {
        let Ok(entry) = entry else { continue };
        let declaring = entry.path();
        if declaring.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let declaring_canonical = declaring
            .canonicalize()
            .unwrap_or_else(|_| declaring.clone());
        if declaring_canonical == target {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&declaring) else {
            continue;
        };

        for (value, module) in path_attr_mod_declarations(&contents) {
            // `#[path]` on a module outside an inline `mod` block resolves
            // relative to the directory holding the declaring file. A non
            // `mod.rs` file also owns a directory named after it, so accept
            // either anchor rather than guessing which form the crate uses.
            let mut anchors = vec![search_dir.clone()];
            if let Some(stem) = declaring.file_stem().and_then(|stem| stem.to_str()) {
                if stem != "mod" && stem != "lib" && stem != "main" {
                    anchors.push(search_dir.join(stem));
                }
            }

            let mounted = anchors.into_iter().any(|anchor| {
                let candidate = anchor.join(&value);
                candidate.canonicalize().unwrap_or(candidate) == target
            });
            if !mounted {
                continue;
            }

            let declaring_name = declaring.file_name()?.to_str()?;
            let declaring_routing = if routing_dir.is_empty() {
                declaring_name.to_string()
            } else {
                format!("{routing_dir}/{declaring_name}")
            };
            let owner = module_path_from_routing_file(&declaring_routing);
            return Some(if owner.is_empty() {
                module
            } else {
                format!("{owner}::{module}")
            });
        }
    }

    None
}

/// Converts a package-relative source path into its cargo module path,
/// returning an empty string for crate roots (`src/lib.rs`, `src/main.rs`).
fn module_path_from_routing_file(routing_file: &str) -> String {
    let relative = routing_file
        .strip_prefix("src/")
        .unwrap_or(routing_file)
        .trim_end_matches(".rs")
        .trim_end_matches("/mod");
    if relative == "lib" || relative == "main" || relative == "mod" {
        return String::new();
    }
    relative.replace('/', "::")
}

/// Extracts `(path_value, module_name)` pairs from `#[path = "..."] mod x;`
/// declarations. Intervening attributes such as `#[cfg(test)]`, comments, and
/// blank lines are tolerated between the attribute and the `mod` item.
fn path_attr_mod_declarations(contents: &str) -> Vec<(String, String)> {
    let mut declarations = Vec::new();
    let mut pending: Option<String> = None;

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with("#[path") {
            pending = trimmed
                .split_once('"')
                .and_then(|(_, rest)| rest.split_once('"'))
                .map(|(value, _)| value.to_string());
            continue;
        }
        if trimmed.starts_with("#[") || trimmed.starts_with("#!") {
            continue;
        }
        if let Some(value) = pending.take() {
            if let Some(module) = parse_mod_declaration_ident(trimmed) {
                declarations.push((value, module));
            }
        }
    }

    declarations
}

/// Parses the module name out of a `mod x;` item, tolerating visibility
/// modifiers. Returns `None` for inline `mod x { ... }` blocks and non-module
/// lines.
fn parse_mod_declaration_ident(line: &str) -> Option<String> {
    let mut rest = line.trim();
    if let Some(after) = rest.strip_prefix("pub") {
        let after = after.trim_start();
        rest = match after.strip_prefix('(') {
            Some(inner) => inner.split_once(')')?.1.trim_start(),
            None => after,
        };
    }
    let rest = rest.strip_prefix("mod")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let ident = rest.trim().strip_suffix(';')?.trim();
    if ident.is_empty() || !ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(ident.to_string())
}

fn exclusive_changed_test_env(
    files: &[String],
    config: &TestChangedFileExclusiveEnv,
) -> Vec<(String, String)> {
    if files.is_empty()
        || files
            .iter()
            .any(|file| !exclusive_route_matches(config, file))
    {
        return Vec::new();
    }

    vec![
        (
            "HOMEBOY_TEST_SCOPE_KIND".to_string(),
            "exclusive_env".to_string(),
        ),
        (
            "HOMEBOY_TEST_SCOPE_ENV_NAME".to_string(),
            config.name.clone(),
        ),
        ("HOMEBOY_TEST_SCOPE_ENV_VALUE".to_string(), files.join("\n")),
    ]
}

fn exclusive_route_matches(config: &TestChangedFileExclusiveEnv, file: &str) -> bool {
    if !config.extensions.is_empty() && has_extension(file, &config.extensions) {
        return true;
    }

    config
        .globs
        .iter()
        .any(|pattern| glob_match::glob_match(pattern, file))
}

fn has_extension(file: &str, extensions: &[String]) -> bool {
    Path::new(file)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extensions.iter().any(|expected| expected == extension))
}

fn component_source_path(component: &Component) -> PathBuf {
    let expanded = shellexpand::tilde(&component.local_path);
    PathBuf::from(expanded.as_ref())
}

/// Resolve drift detection options from the component's linked test extension.
///
/// `test.drift` is the manifest contract for extension-owned drift behavior.
/// Build manifests are the union of every linked extension's
/// `test.build_manifests`.
pub fn resolve_drift_options(
    component: &Component,
    since: &str,
) -> homeboy_core::error::Result<DriftOptions> {
    let source_path = component_source_path(component);
    let mut declared = None;
    let mut build_manifests = Vec::new();

    if let Some(extensions) = &component.extensions {
        for extension_id in extensions.keys() {
            let manifest = crate::extension::catalog::load_extension(extension_id)?;
            build_manifests.extend_from_slice(manifest.test_build_manifests());
            if let (None, Some(config)) = (&declared, manifest.test_drift()) {
                declared = Some(DriftOptions::from_config(
                    &source_path,
                    since,
                    &config,
                    manifest.provided_file_extensions(),
                ));
            }
        }
    }

    let mut opts = declared.unwrap_or_else(|| {
        DriftOptions::from_config(
            &source_path,
            since,
            &homeboy_core::defaults::extension_provided_test_drift_config(),
            &[],
        )
    });
    opts.build_manifests = build_manifests;
    Ok(opts)
}

/// Extension test contracts use component-relative, not repository-relative,
/// paths. Dependency files are handled separately by the scope planner.
fn component_relative_changed_files<'a>(
    prefix: Option<&str>,
    changes: impl IntoIterator<Item = &'a ChangedFile>,
) -> Vec<ChangedFile> {
    changes
        .into_iter()
        .filter_map(|file| {
            let path = &file.path;
            let path = match prefix {
                // The separator check avoids treating sibling paths such as
                // `wordpress-tools/**` as belonging to `wordpress/**`.
                Some(prefix) => path
                    .strip_prefix(prefix)
                    .and_then(|path| path.strip_prefix('/'))?
                    .to_string(),
                None => path.clone(),
            };
            Some(ChangedFile {
                path,
                state: file.state,
            })
        })
        .collect()
}

/// Select the test files a change impacts: changed test paths, test files that
/// drift detection flags as needing a re-run, changed inline tests, and Rust
/// support files that Cargo can route.
fn compute_changed_test_files_with_drift_options(
    component: &Component,
    changes: &[ChangedFile],
    opts: &DriftOptions,
) -> homeboy_core::error::Result<Vec<String>> {
    // A deleted file still selects the tests that name what it defined.
    let all_paths: Vec<String> = changes.iter().map(|file| file.path.clone()).collect();
    let report = drift::detect_drift_for_changed_files(&component.id, opts, &all_paths)?;
    // Only a file that is still there can itself be a test to run.
    let changed_files: Vec<String> = changes
        .iter()
        .filter(|file| file.state != ChangedFileState::Removed)
        .map(|file| file.path.clone())
        .collect();
    let mut selected: BTreeSet<String> = BTreeSet::new();

    selected.extend(
        changed_files
            .iter()
            .filter(|file| is_direct_changed_test_path(file))
            .cloned(),
    );

    for drifted in &report.drifted_tests {
        selected.insert(drifted.test_file.clone());
    }

    selected.extend(inline_test_sources(opts, &changed_files));
    // Cargo routing can select the owning crate even when drift finds no
    // symbol references and the changed fixture declares no tests of its own.
    let rust_support_files = changed_files.iter().filter(|file| {
        file.ends_with("test_support.rs")
            && cargo_relative_test_path(component, file)
                .is_some_and(|path| is_rust_test_support_source(&path))
    });
    let mut rust_support_files = rust_support_files.peekable();
    if rust_support_files.peek().is_some()
        && resolve_test_command(component)
            .and_then(|context| test_changed_file_routing(&context.extension_id))
            .is_ok_and(|routing| {
                routing.is_some_and(|routing| {
                    routing.strategy == TestChangedFileRoutingStrategy::RustCargo
                })
            })
    {
        selected.extend(rust_support_files.cloned());
    }

    Ok(selected.into_iter().collect())
}

/// Select changed source files that carry their own unit tests.
///
/// Languages with inline tests (Rust's `#[cfg(test)] mod tests`) keep the tests
/// that cover a change inside the changed file itself. Drift only ever maps a
/// change to *separate* files that reference its symbols, so without this the
/// tests sitting directly beside an edit are the ones least likely to run —
/// which is how two regressions shipped in `76c8c99a8` with their covering
/// tests untouched. (#10465)
///
/// Only files that actually declare a test function are selected: emitting a
/// filter for a file with no tests would match zero tests, which the runner
/// treats as a failure.
fn inline_test_sources(opts: &DriftOptions, changed_files: &[String]) -> Vec<String> {
    if !opts.inline_tests {
        return Vec::new();
    }

    changed_files
        .iter()
        .filter(|file| drift::is_inline_test_source(opts, file))
        .cloned()
        .collect()
}

/// Compute the changed test scope for an already resolved change set.
pub fn compute_changed_test_scope_for_files(
    component: &Component,
    git_ref: &str,
    changes: &ChangeSet,
) -> homeboy_core::error::Result<TestScopeOutput> {
    Ok(plan_changed_test_scope(component, git_ref, Some(changes))?.scope)
}

struct ChangedTestPlan {
    scope: TestScopeOutput,
    has_relevant_changes: bool,
    dependency_changes: Vec<String>,
}

fn plan_changed_test_scope(
    component: &Component,
    git_ref: &str,
    precomputed_changes: Option<&ChangeSet>,
) -> homeboy_core::error::Result<ChangedTestPlan> {
    let source = component_source_path(component);
    let changes = match precomputed_changes {
        Some(changes) => changes,
        None => &git::get_changes_since(&source.to_string_lossy(), git_ref)?,
    };
    let opts = resolve_drift_options(component, git_ref)?;
    let root = git::get_git_root(&source.to_string_lossy()).ok();
    let prefix = root
        .as_deref()
        .and_then(|root| git::component_path_prefix_in(root, &source.to_string_lossy()))
        .map(|prefix| prefix.replace('\\', "/"));
    let files: Vec<_> = changes
        .files()
        .iter()
        .map(|file| ChangedFile {
            path: file.path.replace('\\', "/"),
            state: file.state,
        })
        .collect();
    let dependencies = match root.as_deref() {
        Some(root) if !files.is_empty() => {
            crate::component::changed::changed_validation_dependencies(
                Path::new(root),
                &source,
                files.iter().map(|file| file.path.as_str()),
            )?
        }
        _ => Vec::new(),
    };
    let dependency_paths: BTreeSet<_> = dependencies.iter().map(|change| change.path).collect();
    let changed_files = component_relative_changed_files(
        prefix.as_deref(),
        files
            .iter()
            .filter(|file| !dependency_paths.contains(file.path.as_str())),
    );
    let selected_files =
        compute_changed_test_files_with_drift_options(component, &changed_files, &opts)?;
    if selected_files.is_empty() && !opts.has_usable_patterns() {
        homeboy_core::log_status!(
            "drift",
            "component '{}' resolved no source/test drift patterns; every changed \
             file except documentation runs the full suite. Configure a language \
             extension with file_extensions to restore precise scoping.",
            component.id
        );
    }
    // A relocation refactor (symbol moved between files, unchanged name and
    // behavior) is coverage-neutral: it introduces no new untested surface, so
    // it must not trigger the full-suite fallback. (#8927)
    let relocation_only = if selected_files.is_empty() {
        drift::relocation_only_source_files(&opts, &changed_files)
    } else {
        BTreeSet::new()
    };
    let mut source_changes_without_tests: Vec<_> = changed_files
        .iter()
        .map(|file| &file.path)
        .filter(|path| match opts.change_effect(path) {
            ChangeEffect::Documentation => false,
            ChangeEffect::Source => selected_files.is_empty() && !relocation_only.contains(*path),
            ChangeEffect::Unknown => true,
        })
        .cloned()
        .collect();

    let mut dependency_changes = Vec::new();
    for change in dependencies {
        if opts.change_effect(change.relative) != ChangeEffect::Documentation {
            source_changes_without_tests.push(change.path.to_string());
            dependency_changes.push(format!("{}: {}", change.id, change.path));
        }
    }

    Ok(ChangedTestPlan {
        scope: TestScopeOutput {
            mode: "changed".to_string(),
            changed_since: Some(git_ref.to_string()),
            selected_count: selected_files.len(),
            selected_files,
            source_changes_without_tests,
            widened_from: None,
            widening_reason: None,
            widening_files: Vec::new(),
        },
        has_relevant_changes: !changed_files.is_empty() || !dependency_paths.is_empty(),
        dependency_changes,
    })
}

/// Compute changed test scope with metadata for command-layer output.
///
/// Reads the change set that `review` hands to
/// [`compute_changed_test_scope_for_files`], so both entry points agree.
pub fn compute_changed_test_scope(
    component: &Component,
    git_ref: &str,
) -> homeboy_core::error::Result<TestScopeOutput> {
    Ok(plan_changed_test_scope(component, git_ref, None)?.scope)
}

/// True when a changed file is itself a test to select. Shared fixtures are
/// not: which tests read them is unknown.
fn is_direct_changed_test_path(file: &str) -> bool {
    if file.starts_with("tests/fixtures/") {
        return false;
    }

    let path_lower = file.to_lowercase();
    path_lower.starts_with("tests/")
        || path_lower.starts_with("test/")
        || path_lower.starts_with("__tests__/")
        || path_lower.contains("/tests/")
        || path_lower.contains("/test/")
        || path_lower.contains("/__tests__/")
        || is_test_file_name(file)
}

/// True when the file name alone marks a test, wherever the file lives.
fn is_test_file_name(file: &str) -> bool {
    let file_name = file.rsplit('/').next().unwrap_or(file);
    homeboy_core::defaults::extension_provided_direct_test_file_suffixes()
        .iter()
        .any(|suffix| file_name.ends_with(suffix))
        || (file_name.starts_with("test_") && file_name.ends_with(".py"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_extension_contract::{TestDriftConfig, TestSettingStringPredicate};
    use std::fs;

    use tempfile::TempDir;

    fn projection(optional: bool) -> TestSecretEnvProjection {
        TestSecretEnvProjection {
            when: TestSettingStringPredicate {
                path: vec!["service".to_string(), "mode".to_string()],
                equals: "remote".to_string(),
            },
            names_path: vec!["service".to_string(), "secret_env".to_string()],
            optional,
        }
    }

    fn assert_union_candidates(env: &[(String, String)], expected: &[&str]) {
        assert!(env.contains(&(
            "HOMEBOY_TEST_SCOPE_KIND".to_string(),
            "rust_changed_union".to_string()
        )));
        let selection = env
            .iter()
            .find(|(key, _)| key == "HOMEBOY_RUST_CHANGED_TEST_SELECTION_JSON")
            .map(|(_, value)| value)
            .expect("changed Rust selection");
        let candidates = serde_json::from_str::<serde_json::Value>(selection)
            .expect("selection JSON")["candidates"]
            .as_array()
            .expect("selection candidates")
            .iter()
            .map(|candidate| {
                let module = candidate["module"].as_str().unwrap_or_default();
                format!(
                    "{}::{}::{}::{}",
                    candidate["package"].as_str().unwrap(),
                    candidate["target_kind"].as_str().unwrap_or_default(),
                    candidate["target"].as_str().unwrap_or_default(),
                    module
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(candidates, expected);
    }

    #[test]
    fn rust_changed_selection_is_bounded_and_written_in_the_run_dir() {
        let run_dir = homeboy_core::engine::run_dir::RunDir::create().expect("run dir");
        let selection = r#"{"schema":"homeboy/rust-changed-test-selection/v2","candidates":[]}"#;
        let path = write_rust_changed_selection(&run_dir, selection).expect("selection artifact");
        assert_eq!(
            std::fs::read_to_string(path).expect("selection contents"),
            selection
        );
        assert!(write_rust_changed_selection(&run_dir, &"x".repeat(1024 * 1024 + 1)).is_none());
        std::fs::remove_dir_all(run_dir.path()).expect("remove run dir");
        assert!(write_rust_changed_selection(&run_dir, selection).is_none());
    }

    #[test]
    fn conditional_secret_projection_composes_static_and_matching_names() {
        let names = effective_secret_env_names(
            &["STATIC_SECRET".to_string()],
            &[projection(false)],
            r#"{"service":{"mode":"remote","secret_env":{"password":"REMOTE_PASSWORD","user":"REMOTE_USER"}}}"#,
        )
        .expect("matching projection");

        assert_eq!(names, ["REMOTE_PASSWORD", "REMOTE_USER", "STATIC_SECRET"]);
        assert_eq!(
            effective_secret_env_names(
                &["STATIC_SECRET".to_string()],
                &[projection(false)],
                r#"{"service":{"mode":"local"}}"#,
            )
            .expect("non-matching projection"),
            ["STATIC_SECRET"]
        );
    }

    #[test]
    fn conditional_secret_projection_handles_optional_and_malformed_settings() {
        assert!(effective_secret_env_names(
            &[],
            &[projection(true)],
            r#"{"service":{"mode":"remote"}}"#,
        )
        .expect("absent optional path")
        .is_empty());

        for settings in [
            r#"{"service":"not-an-object"}"#,
            r#"{"service":{"mode":7}}"#,
            r#"{"service":{"mode":"remote","secret_env":"not-an-object"}}"#,
            r#"{"service":{"mode":"remote","secret_env":{"password":7}}}"#,
            r#"{"service":{"mode":"remote","secret_env":{"password":"raw-secret-value"}}}"#,
        ] {
            let error = effective_secret_env_names(&[], &[projection(false)], settings)
                .expect_err("malformed projection must fail closed");
            assert!(!error.to_string().contains("raw-secret-value"));
        }
    }

    #[test]
    fn conditional_secret_projection_rejects_duplicate_identities() {
        for (static_names, settings) in [
            (
                vec!["REMOTE_SECRET".to_string()],
                r#"{"service":{"mode":"remote","secret_env":{"password":"REMOTE_SECRET"}}}"#,
            ),
            (
                Vec::new(),
                r#"{"service":{"mode":"remote","secret_env":{"password":"REMOTE_SECRET","user":"REMOTE_SECRET"}}}"#,
            ),
        ] {
            assert!(
                effective_secret_env_names(&static_names, &[projection(false)], settings,).is_err()
            );
        }
    }

    #[test]
    fn drift_options_anchor_configured_dirs_at_root_and_any_depth() {
        let dir = TempDir::new().expect("temp dir should be created");
        // (declared file_extensions, expected extension); an empty declaration
        // falls back to the extension's own file extensions.
        for (file_extensions, ext) in [(vec!["php".to_string()], "php"), (Vec::new(), "rs")] {
            let config = TestDriftConfig {
                source_dirs: vec!["src".to_string(), "inc".to_string()],
                test_dirs: vec!["tests".to_string()],
                file_extensions,
                inline_tests: false,
            };

            let opts =
                DriftOptions::from_config(dir.path(), "HEAD~1", &config, &["rs".to_string()]);

            assert_eq!(
                opts.source_patterns,
                vec![
                    format!("src/**/*.{ext}"),
                    format!("**/src/**/*.{ext}"),
                    format!("inc/**/*.{ext}"),
                    format!("**/inc/**/*.{ext}"),
                ]
            );
            assert_eq!(
                opts.test_patterns,
                vec![format!("tests/**/*.{ext}"), format!("**/tests/**/*.{ext}")]
            );
        }
    }

    #[test]
    fn changed_test_files_select_themselves_but_shared_fixtures_do_not() {
        for (file, selected) in [
            ("tests/fixtures/other.json", false),
            ("src/core/extension/test/mod.rs", true),
            ("src/core/audit_test.rs", true),
            ("crates/homeboy-core/src/extension/test/report.rs", true),
        ] {
            assert_eq!(is_direct_changed_test_path(file), selected, "{file}");
        }
    }

    #[test]
    fn production_change_selects_transitive_workspace_dependents_but_tests_stay_narrow() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        for (name, dependency) in [
            ("homeboy-core", ""),
            ("dependent", "[dependencies]\nrenamed = { package = \"homeboy-core\", path = \"../homeboy-core\", optional = true }\n"),
            ("transitive", "[dev-dependencies]\ndependent = { path = \"../dependent\" }\n"),
            ("unrelated", ""),
        ] {
            let root = dir.path().join(format!("crates/{name}"));
            fs::create_dir_all(root.join("src/api/tests")).unwrap();
            fs::write(root.join("Cargo.toml"), format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{dependency}"
            )).unwrap();
            fs::write(root.join("src/lib.rs"), "pub fn api() {}\n#[cfg(test)] mod tests;").unwrap();
            fs::write(root.join("src/api/tests/scope.rs"), "#[test] fn api_works() {}").unwrap();
        }
        let component = Component::new(
            "fixture".into(),
            dir.path().to_string_lossy().into(),
            "/tmp/remote".into(),
            None,
        );
        let env =
            rust_cargo_changed_test_env(&component, &["crates/homeboy-core/src/lib.rs".into()]);
        assert_union_candidates(
            &env,
            &[
                "dependent::lib::dependent::",
                "homeboy-core::lib::homeboy_core::",
                "transitive::lib::transitive::",
            ],
        );
        let env = rust_cargo_changed_test_env(
            &component,
            &["crates/homeboy-core/src/api/tests/scope.rs".into()],
        );
        assert_union_candidates(
            &env,
            &["homeboy-core::lib::homeboy_core::api::tests::scope"],
        );
    }

    #[test]
    fn rust_cargo_changed_routing_emits_integration_args() {
        let dir = TempDir::new().expect("temp dir should be created");
        std::fs::create_dir_all(dir.path().join("tests")).expect("test directory");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        std::fs::write(
            dir.path().join("tests/integration_scope.rs"),
            "#[test] fn runs() {}",
        )
        .expect("integration test");
        std::fs::write(
            dir.path().join("tests/another_scope.rs"),
            "#[test] fn runs() {}",
        )
        .expect("integration test");
        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(
            &component,
            &[
                "tests/integration_scope.rs".to_string(),
                "tests/another_scope.rs".to_string(),
            ],
        );

        assert_union_candidates(
            &env,
            &[
                "fixture::test::another_scope::",
                "fixture::test::integration_scope::",
            ],
        );
    }

    #[test]
    fn rust_cargo_changed_production_source_routes_to_the_whole_lib_target() {
        // (owning module contents, changed source contents): whether the
        // changed module has inline tests, a sibling `tests.rs`, or no
        // determinable test module, production source runs the lib target.
        for (owner, source, sibling_tests) in [
            ("mod changed;\n", "pub fn trim() {}\n", false),
            (
                "mod changed;\n\n#[cfg(test)]\nmod tests;\n",
                "pub fn cleanup() {}\n",
                true,
            ),
            (
                "mod changed;\n\n#[cfg(test)]\nmod tests;\n",
                "pub fn reap() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn reaps() {}\n}\n",
                true,
            ),
        ] {
            let dir = TempDir::new().expect("temp dir should be created");
            fs::create_dir_all(dir.path().join("src/core")).expect("source directory");
            fs::write(
                dir.path().join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
            )
            .expect("manifest");
            fs::write(dir.path().join("src/lib.rs"), "mod core;").expect("lib target");
            fs::write(dir.path().join("src/core/mod.rs"), owner).expect("owning module");
            fs::write(dir.path().join("src/core/changed.rs"), source).expect("changed source");
            if sibling_tests {
                fs::write(
                    dir.path().join("src/core/tests.rs"),
                    "#[test]\nfn sibling() {}\n",
                )
                .expect("sibling test module");
            }
            let component = Component::new(
                "fixture-component".to_string(),
                dir.path().to_string_lossy().to_string(),
                "/tmp/remote".to_string(),
                None,
            );

            let env = rust_cargo_changed_test_env(&component, &["src/core/changed.rs".to_string()]);

            assert_union_candidates(&env, &["fixture::lib::fixture::"]);
        }
    }

    #[test]
    fn rust_cargo_changed_routing_unions_exact_sorted_identities() {
        let dir = TempDir::new().expect("temp dir should be created");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .expect("workspace manifest");
        for (name, module) in [("alpha-pkg", "first"), ("beta-pkg", "second")] {
            let crate_dir = dir.path().join(format!("crates/{name}"));
            fs::create_dir_all(crate_dir.join("src")).expect("source directory");
            fs::write(
                crate_dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .expect("member manifest");
            fs::write(crate_dir.join("src/lib.rs"), "pub fn value() {}").expect("lib target");
            fs::write(
                crate_dir.join(format!("src/{module}.rs")),
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn runs() {}\n}\n",
            )
            .expect("inline tests");
        }
        let alpha_tests = dir.path().join("crates/alpha-pkg/tests");
        fs::create_dir_all(&alpha_tests).expect("integration directory");
        fs::write(alpha_tests.join("api.rs"), "#[test] fn api_runs() {}")
            .expect("integration test");
        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(
            &component,
            &[
                "crates/beta-pkg/src/second.rs".to_string(),
                "crates/alpha-pkg/tests/api.rs".to_string(),
                "crates/alpha-pkg/src/first.rs".to_string(),
                "crates/beta-pkg/src/second.rs".to_string(),
                "crates/alpha-pkg/tests/deleted.rs".to_string(),
            ],
        );

        assert_union_candidates(
            &env,
            &[
                "alpha-pkg::lib::alpha_pkg::",
                "alpha-pkg::test::api::",
                "beta-pkg::lib::beta_pkg::",
            ],
        );
    }

    #[test]
    fn rust_cargo_changed_routing_falls_back_without_an_owning_package() {
        let dir = TempDir::new().expect("temp dir should be created");
        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(
            &component,
            &["packages/example/src/tests/scope.rs".to_string()],
        );

        assert!(
            env.contains(&("HOMEBOY_TEST_SCOPE_KIND".to_string(), "full".to_string())),
            "env: {env:?}"
        );
        assert!(!env.iter().any(|(key, _)| key == "HOMEBOY_TEST_RUNNER_ARGS"));
    }

    #[test]
    fn rust_cargo_changed_routing_scopes_inline_support_to_parent_tests() {
        let dir = TempDir::new().expect("temp dir should be created");
        let support_rel = "src/commands/agent_task/tests/support.rs";
        let support_path = dir.path().join(support_rel);
        std::fs::create_dir_all(support_path.parent().expect("parent dir"))
            .expect("create support module dirs");
        std::fs::write(
            &support_path,
            "//! Shared helpers for the agent-task command tests.\n\npub(crate) fn fixture() {}\n",
        )
        .expect("write support module");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "").unwrap();

        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(&component, &[support_rel.to_string()]);
        assert_union_candidates(
            &env,
            &["fixture::lib::fixture::commands::agent_task::tests"],
        );
        for relative in [
            "src/commands/agent_task/tests/helpers/fixture.rs",
            "src/commands/agent_task/tests/mod.rs",
        ] {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "pub fn fixture() {}").unwrap();
            let env = rust_cargo_changed_test_env(&component, &[relative.into()]);
            assert_union_candidates(
                &env,
                &["fixture::lib::fixture::commands::agent_task::tests"],
            );
        }
    }

    #[test]
    fn rust_cargo_changed_routing_maps_nested_integration_targets() {
        // Exercise package-relative routing in a workspace, all Cargo entry
        // layouts, nested mod.rs files, support files, and genuine orphans.
        for (manifest_extra, entry, changed, expected) in [
            (
                "",
                "tests/cli_binary.rs",
                "tests/cli_binary/notification.rs",
                Some("fixture::test::cli_binary::notification"),
            ),
            (
                "",
                "tests/cli_binary.rs",
                "tests/cli_binary/deep/mod.rs",
                Some("fixture::test::cli_binary::deep"),
            ),
            (
                "",
                "tests/cli_binary/main.rs",
                "tests/cli_binary/deep/case.rs",
                Some("fixture::test::cli_binary::deep::case"),
            ),
            (
                "\n[[test]]\nname = 'custom'\npath = 'integration/entry.rs'\n",
                "integration/entry.rs",
                "integration/entry/case.rs",
                Some("fixture::test::custom::case"),
            ),
            (
                "",
                "tests/cli_binary.rs",
                "tests/cli_binary/support.rs",
                Some("fixture::test::cli_binary::"),
            ),
            (
                "\n[[test]]\nname = 'custom'\npath = 'integration/entry.rs'\n",
                "integration/entry.rs",
                "integration/case.rs",
                Some("fixture::test::custom::renamed"),
            ),
            ("", "tests/unrelated.rs", "tests/orphan/case.rs", None),
        ] {
            let dir = TempDir::new().unwrap();
            let root = dir.path().join("crates/fixture");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("Cargo.toml"),
                format!("[package]\nname = 'fixture'\nversion = '0.1.0'\n{manifest_extra}"),
            )
            .unwrap();
            for path in [entry, changed] {
                std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                let contents = if path == entry && changed == "integration/case.rs" {
                    "#[path = \"case.rs\"]\nmod renamed;"
                } else if path.ends_with("support.rs") {
                    "pub fn helper() {}"
                } else {
                    "#[test]\nfn works() {}"
                };
                std::fs::write(root.join(path), contents).unwrap();
            }
            let component = Component::new(
                "fixture".into(),
                dir.path().to_string_lossy().into(),
                "/tmp/remote".into(),
                None,
            );
            let env =
                rust_cargo_changed_test_env(&component, &[format!("crates/fixture/{changed}")]);
            if let Some(expected) = expected {
                assert!(
                    env.iter().any(|(_, value)| value == "rust_changed_union"),
                    "{entry} / {changed}: {env:?}"
                );
                assert_union_candidates(&env, &[expected]);
            } else {
                assert!(
                    env.contains(&("HOMEBOY_TEST_SCOPE_KIND".into(), "full".into())),
                    "{env:?}"
                );
            }
        }
    }

    #[test]
    fn rust_cargo_changed_routing_keeps_filter_when_inline_module_declares_tests() {
        let dir = TempDir::new().expect("temp dir should be created");
        std::fs::create_dir_all(dir.path().join("src")).expect("source directory");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn fixture() {}").expect("lib target");
        let test_rel = "src/commands/agent_task/tests/lifecycle.rs";
        let test_path = dir.path().join(test_rel);
        std::fs::create_dir_all(test_path.parent().expect("parent dir"))
            .expect("create test module dirs");
        std::fs::write(
            &test_path,
            "#[test]\nfn runs() { assert!(true); }\n\n#[tokio::test]\nasync fn runs_async() {}\n",
        )
        .expect("write inline test module");

        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(&component, &[test_rel.to_string()]);

        assert_union_candidates(
            &env,
            &["fixture::lib::fixture::commands::agent_task::tests::lifecycle"],
        );
    }

    #[test]
    fn rust_cargo_changed_routing_uses_path_attr_mount_instead_of_file_name() {
        // Mirrors homeboy-agents: `cook.rs` mounts `cook_tests.rs` as its
        // `tests` module, so the filter must target `...::cook::tests` rather
        // than the `...::cook_tests` the file name implies.
        let dir = TempDir::new().expect("temp dir should be created");
        std::fs::create_dir_all(dir.path().join("src")).expect("source directory");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn fixture() {}").expect("lib target");
        let module_dir = dir.path().join("src/agent_task_service");
        std::fs::create_dir_all(&module_dir).expect("create module dirs");
        std::fs::write(
            module_dir.join("cook.rs"),
            "pub fn cook() {}\n\n#[cfg(test)]\n#[path = \"cook_tests.rs\"]\nmod tests;\n",
        )
        .expect("write owning module");
        std::fs::write(
            module_dir.join("cook_tests.rs"),
            "#[test]\nfn cooks() { assert!(true); }\n",
        )
        .expect("write mounted test module");

        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(
            &component,
            &["src/agent_task_service/cook_tests.rs".to_string()],
        );

        assert_union_candidates(
            &env,
            &["fixture::lib::fixture::agent_task_service::cook::tests"],
        );
    }

    #[test]
    fn rust_cargo_changed_routing_keeps_file_name_when_no_path_attr_mount_exists() {
        let dir = TempDir::new().expect("temp dir should be created");
        std::fs::create_dir_all(dir.path().join("src")).expect("source directory");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn fixture() {}").expect("lib target");
        let module_dir = dir.path().join("src/agent_task_service");
        std::fs::create_dir_all(&module_dir).expect("create module dirs");
        // A sibling that mounts a *different* file must not capture this one.
        std::fs::write(
            module_dir.join("cook.rs"),
            "#[cfg(test)]\n#[path = \"other_tests.rs\"]\nmod tests;\n",
        )
        .expect("write owning module");
        std::fs::write(
            module_dir.join("cook_tests.rs"),
            "#[test]\nfn cooks() { assert!(true); }\n",
        )
        .expect("write standalone test module");

        let component = Component::new(
            "fixture-component".to_string(),
            dir.path().to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        );

        let env = rust_cargo_changed_test_env(
            &component,
            &["src/agent_task_service/cook_tests.rs".to_string()],
        );

        assert_union_candidates(
            &env,
            &["fixture::lib::fixture::agent_task_service::cook_tests"],
        );
    }

    #[test]
    fn file_declares_test_function_detects_attribute_variants() {
        assert!(file_declares_test_function("#[test]\nfn a() {}"));
        assert!(file_declares_test_function("    #[test]\n    fn a() {}"));
        assert!(file_declares_test_function(
            "#[tokio::test]\nasync fn a() {}"
        ));
        assert!(file_declares_test_function(
            "#[test(flavor = \"x\")]\nfn a() {}"
        ));
        assert!(!file_declares_test_function("pub fn helper() {}"));
        assert!(!file_declares_test_function(
            "#[derive(Debug)]\nstruct Latest;"
        ));
        assert!(!file_declares_test_function("// #[test] in a comment"));
    }

    #[test]
    fn positional_passthrough_translates_filter_flag_to_runner_filter() {
        let filter = TestPassthroughFilter {
            strategy: TestPassthroughFilterStrategy::RunnerPositional,
        };
        for args in [
            vec!["--filter=core::daemon", "--", "--nocapture"],
            vec!["--filter", "core::daemon", "--", "--nocapture"],
        ] {
            let args = args.into_iter().map(String::from).collect::<Vec<_>>();
            assert_eq!(
                normalize_filter_passthrough_args(&args, &filter),
                ["core::daemon", "--", "--nocapture"],
                "{args:?}"
            );
        }
    }

    #[test]
    fn exclusive_changed_routing_only_sets_env_when_all_files_match() {
        let config = TestChangedFileExclusiveEnv {
            name: "HOMEBOY_FIXTURE_HOST_SMOKE_FILES".to_string(),
            globs: vec!["tests/**/*-smoke.php".to_string()],
            extensions: Vec::new(),
        };

        let env = exclusive_changed_test_env(
            &[
                "tests/import-agent-ability-smoke.php".to_string(),
                "tests/nested/queue-routing-smoke.php".to_string(),
            ],
            &config,
        );

        assert!(env.contains(&(
            "HOMEBOY_TEST_SCOPE_KIND".to_string(),
            "exclusive_env".to_string()
        )));
        assert!(env.contains(&(
            "HOMEBOY_TEST_SCOPE_ENV_VALUE".to_string(),
            "tests/import-agent-ability-smoke.php\ntests/nested/queue-routing-smoke.php"
                .to_string()
        )));

        assert!(exclusive_changed_test_env(
            &[
                "tests/import-agent-ability-smoke.php".to_string(),
                "tests/Unit/FooTest.php".to_string(),
            ],
            &config,
        )
        .is_empty());
    }

    #[test]
    fn component_relative_changed_files_normalizes_separators_and_excludes_siblings() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let component_root = root.join("wordpress");
        fs::create_dir_all(&component_root).expect("component dir");
        homeboy_test_support::git::GitFixture::new(root.as_ref())
            .try_execute(&["init"])
            .expect("git init");

        for (source, paths, expected) in [
            (
                component_root.as_path(),
                &[
                    "wordpress\\tests\\selected-smoke.mjs",
                    "wordpress-tools\\tests\\sibling-smoke.mjs",
                    "outside\\tests\\outside-smoke.mjs",
                ][..],
                "tests/selected-smoke.mjs",
            ),
            (root, &["tests\\root-smoke.mjs"][..], "tests/root-smoke.mjs"),
        ] {
            let component = Component {
                local_path: source.to_string_lossy().into_owned(),
                ..Default::default()
            };
            let changes = ChangeSet::from_edited_paths(paths.iter().map(|path| path.to_string()));
            let scope = compute_changed_test_scope_for_files(&component, "HEAD", &changes).unwrap();
            assert_eq!(scope.selected_files, [expected]);
        }
    }

    /// Initialize a git repo with a committed baseline (`src/lib.rs`,
    /// `README.md`) so a follow-up commit can be diffed with `HEAD~1`.
    fn init_scope_repo(root: &Path) -> Component {
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='scope-test'\nversion='0.1.0'\n",
        )
        .expect("Cargo.toml");
        fs::write(root.join("src/lib.rs"), "pub fn thing() {}\n").expect("lib");
        fs::write(root.join("README.md"), "# scope-test\n").expect("readme");

        for args in [
            vec!["init"],
            vec!["config", "user.email", "tests@example.com"],
            vec!["config", "user.name", "Tests"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            homeboy_test_support::git::GitFixture::new(root.as_ref())
                .try_execute(&args)
                .expect("git setup command");
        }

        Component::new(
            "scope-test".to_string(),
            root.to_string_lossy().to_string(),
            "/tmp/remote".to_string(),
            None,
        )
    }

    #[test]
    fn compute_changed_test_scope_detects_new_test_file() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let component = init_scope_repo(root);
        commit_changes(root, &[("tests/scope_test.rs", "#[test]\nfn smoke(){}\n")]);

        let output = compute_changed_test_scope(&component, "HEAD~1")
            .expect("scope computation should succeed");

        assert_eq!(output.mode, "changed");
        assert_eq!(output.changed_since, Some("HEAD~1".to_string()));
        assert!(
            output
                .selected_files
                .iter()
                .any(|f| f.ends_with("tests/scope_test.rs")),
            "expected changed test file to be included"
        );
    }

    /// Link `component` to an installed extension that selects tests the way the
    /// shipped Rust extension does.
    fn link_rust_scope_extension(home: &Path, component: &mut Component) {
        let extension = home.join(".config/homeboy/extensions/scope-rust");
        fs::create_dir_all(&extension).unwrap();
        fs::write(
            extension.join("scope-rust.json"),
            r#"{"name":"Rust scope fixture","version":"1.0.0","test":{"extension_script":"test.sh","changed_file_routing":{"strategy":"rust_cargo"},"drift":{"source_dirs":["src"],"test_dirs":["tests"],"file_extensions":["rs"],"inline_tests":true}}}"#,
        )
        .unwrap();
        fs::write(extension.join("test.sh"), "#!/bin/sh\n").unwrap();
        component.extensions = Some(std::collections::HashMap::from([(
            "scope-rust".into(),
            Default::default(),
        )]));
    }

    #[test]
    fn rust_test_support_only_change_routes_to_owning_crate() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let dir = TempDir::new().unwrap();
            let root = dir.path();
            let mut component = init_scope_repo(root);
            link_rust_scope_extension(home.path(), &mut component);

            let support = "crates/homeboy-deploy/src/test_support.rs";
            commit_changes(root, &[
                ("Cargo.toml", "[package]\nname = 'scope-test'\nversion = '0.1.0'\n[workspace]\nmembers = ['crates/homeboy-deploy']\n"),
                ("crates/homeboy-deploy/Cargo.toml", "[package]\nname = 'homeboy-deploy'\nversion = '0.1.0'\n"),
                ("crates/homeboy-deploy/src/lib.rs", "#[cfg(test)] mod test_support;\n#[test] fn deploy() { assert!(test_support::fixture()); }\n"),
                ("crates/homeboy-deploy/tests/integration.rs", "#[test] fn integration() {}\n"),
                (support, "pub fn fixture() -> bool { true }\n"),
            ]);
            commit_changes(root, &[(support, "pub fn fixture() -> bool { 1 == 1 }\n")]);

            let scope = compute_changed_test_scope(&component, "HEAD~1").unwrap();
            assert_eq!(scope.selected_files, [support]);
            assert!(scope.source_changes_without_tests.is_empty());
            assert_union_candidates(
                &rust_cargo_changed_test_env(&component, &scope.selected_files),
                &[
                    "homeboy-deploy::lib::homeboy_deploy::",
                    "homeboy-deploy::test::integration::",
                ],
            );

            fs::write(root.join("Cargo.toml"), "not valid Cargo metadata").unwrap();
            let env = rust_cargo_changed_test_env(&component, &scope.selected_files);
            assert!(env
                .iter()
                .any(|(key, value)| key == "HOMEBOY_TEST_SCOPE_KIND" && value == "full"));
        });
    }

    /// A change passes with zero tests only when it is documentation (#21195).
    /// Unmapped source needs the full suite when nothing was selected (#8340); a
    /// file that is neither source nor documentation needs it whatever was
    /// selected. A deleted file and both sides of a rename follow the same rule,
    /// and a deleted test is never selected to run.
    #[test]
    fn changed_scope_flags_every_file_that_no_selected_test_covers() {
        #[derive(Clone, Copy, Debug)]
        enum Change {
            Write(&'static str, &'static str),
            Delete(&'static str),
            Rename(&'static str, &'static str),
        }
        use Change::{Delete, Rename, Write};

        const BASE: &[(&str, &str)] = &[
            ("scripts/old.sh", "#!/bin/sh\necho old\n"),
            ("src/old.rs", "pub fn nothing_names_this() {}\n"),
            ("src/used.rs", "pub fn used_by_a_test() {}\n"),
            ("src/test_support.rs", "pub fn fixture() {}\n"),
            ("tests/used_test.rs", "fn check() { used_by_a_test(); }\n"),
            ("tests/old_test.rs", "#[test]\nfn old() {}\n"),
            ("docs/old.md", "# Old\n"),
        ];
        const DOCS: Change = Write("README.md", "# scope-test\n\nmore docs\n");
        const SCRIPT: Change = Write("scripts/check.sh", "#!/bin/sh\n");
        const SOURCE: Change = Write("src/lib.rs", "pub fn thing() {}\npub fn added() {}\n");
        const TEST: Change = Write("tests/lib_test.rs", "#[test]\nfn smoke() {}\n");
        let test = "tests/lib_test.rs";
        let script = "scripts/check.sh";
        let source = "src/lib.rs";

        homeboy_core::test_support::with_isolated_home(|home| {
            // (changed, (selected, flagged) with an extension, and without one)
            type Expected<'a> = (&'a [&'a str], &'a [&'a str]);
            let cases: &[(&[Change], Expected, Expected)] = &[
                (&[DOCS], (&[], &[]), (&[], &[])),
                (&[SCRIPT], (&[], &[script]), (&[], &[script])),
                (&[DOCS, SCRIPT], (&[], &[script]), (&[], &[script])),
                (&[SOURCE], (&[], &[source]), (&[], &[source])),
                (&[DOCS, SOURCE, TEST], (&[test], &[]), (&[test], &[])),
                // Without an extension a script may be the component's source, so
                // the tests changed beside it keep their scope.
                (
                    &[SCRIPT, SOURCE, TEST],
                    (&[test], &[script]),
                    (&[test], &[]),
                ),
                (
                    &[Delete("scripts/old.sh")],
                    (&[], &["scripts/old.sh"]),
                    (&[], &["scripts/old.sh"]),
                ),
                (
                    &[Delete("src/old.rs")],
                    (&[], &["src/old.rs"]),
                    (&[], &["src/old.rs"]),
                ),
                // A test that names what deleted source defined is selected.
                (
                    &[Delete("src/used.rs")],
                    (&["tests/used_test.rs"], &[]),
                    (&[], &["src/used.rs"]),
                ),
                (
                    &[Delete("tests/old_test.rs")],
                    (&[], &["tests/old_test.rs"]),
                    (&[], &["tests/old_test.rs"]),
                ),
                (
                    &[Delete("src/test_support.rs")],
                    (&[], &["src/test_support.rs"]),
                    (&[], &["src/test_support.rs"]),
                ),
                (&[Delete("docs/old.md")], (&[], &[]), (&[], &[])),
                // A renamed file is not a relocation: its old path is gone.
                (
                    &[Rename("src/old.rs", "src/new.rs")],
                    (&[], &["src/new.rs", "src/old.rs"]),
                    (&[], &["src/new.rs", "src/old.rs"]),
                ),
                (
                    &[Rename("scripts/old.sh", "scripts/new.sh")],
                    (&[], &["scripts/new.sh", "scripts/old.sh"]),
                    (&[], &["scripts/new.sh", "scripts/old.sh"]),
                ),
                (
                    &[Rename("tests/old_test.rs", "tests/new_test.rs")],
                    (&["tests/new_test.rs"], &[]),
                    (&["tests/new_test.rs"], &[]),
                ),
                (
                    &[Rename("docs/old.md", "docs/new.md")],
                    (&[], &[]),
                    (&[], &[]),
                ),
                // Beside selected tests, deleted source keeps the narrow scope as
                // edited source does, and a deleted script does not.
                (
                    &[Delete("src/old.rs"), SOURCE, TEST],
                    (&[test], &[]),
                    (&[test], &[]),
                ),
                (
                    &[Delete("scripts/old.sh"), SOURCE, TEST],
                    (&[test], &["scripts/old.sh"]),
                    (&[test], &[]),
                ),
            ];
            for (changed, with_extension, without_extension) in cases {
                let dir = TempDir::new().expect("temp dir");
                let root = dir.path();
                let unlinked = init_scope_repo(root);
                let mut linked = unlinked.clone();
                link_rust_scope_extension(home.path(), &mut linked);
                commit_changes(root, BASE);
                for change in *changed {
                    match change {
                        Write(path, contents) => {
                            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                            fs::write(root.join(path), contents).unwrap();
                        }
                        Delete(path) => fs::remove_file(root.join(path)).unwrap(),
                        Rename(from, to) => {
                            fs::rename(root.join(from), root.join(to)).unwrap();
                        }
                    }
                }

                let check = |since: &str, changes: Option<&ChangeSet>| {
                    for (component, (selected, flagged)) in
                        [(&linked, with_extension), (&unlinked, without_extension)]
                    {
                        let scope = match changes {
                            Some(changes) => {
                                compute_changed_test_scope_for_files(component, since, changes)
                            }
                            None => compute_changed_test_scope(component, since),
                        }
                        .expect("scope computation should succeed");
                        let context =
                            format!("{changed:?} since {since} with {:?}", component.extensions);
                        assert_eq!(scope.selected_files, *selected, "{context}");
                        assert_eq!(scope.source_changes_without_tests, *flagged, "{context}");
                    }
                };
                // Uncommitted, then committed, then as a gate hands it over.
                check("HEAD", None);
                commit_changes(root, &[]);
                check("HEAD~1", None);
                let committed =
                    git::get_committed_changes_between(&unlinked.local_path, "HEAD~1", "HEAD")
                        .expect("committed changes");
                check("HEAD~1", Some(&committed));
            }
        });
    }

    fn commit_changes(root: &Path, files: &[(&str, &str)]) {
        for (rel, contents) in files {
            if let Some(parent) = Path::new(rel).parent() {
                fs::create_dir_all(root.join(parent)).expect("mkdir");
            }
            fs::write(root.join(rel), contents).expect("write change");
        }
        for args in [vec!["add", "."], vec!["commit", "-m", "change"]] {
            homeboy_test_support::git::GitFixture::new(root.as_ref())
                .try_execute(&args)
                .expect("git change command");
        }
    }

    #[test]
    fn pure_relocation_does_not_flag_false_green() {
        // #8927: relocating a symbol between source files (unchanged name and
        // behavior) is coverage-neutral and must NOT be flagged as a source
        // change without tests, so the changed scope does not widen on
        // refactor/extraction commits.
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let component = init_scope_repo(root);
        // Baseline: two source files, the util lives in util.rs.
        commit_changes(
            root,
            &[
                (
                    "src/util.rs",
                    "pub fn is_git_url(s: &str) -> bool { s.starts_with(\"git@\") }\n",
                ),
                ("src/other.rs", "pub fn other_thing() {}\n"),
            ],
        );
        // Relocate is_git_url from util.rs into other.rs, unchanged.
        commit_changes(
            root,
            &[
                ("src/util.rs", "// util moved out\n"),
                (
                    "src/other.rs",
                    "pub fn other_thing() {}\npub fn is_git_url(s: &str) -> bool { s.starts_with(\"git@\") }\n",
                ),
            ],
        );

        let output = compute_changed_test_scope(&component, "HEAD~1")
            .expect("scope computation should succeed");

        assert_eq!(output.selected_count, 0, "no test should be selected");
        assert!(
            output.source_changes_without_tests.is_empty(),
            "pure relocation must not be flagged as a source change, got {:?}",
            output.source_changes_without_tests
        );
    }
}
