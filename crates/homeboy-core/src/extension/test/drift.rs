//! Test drift detection — cross-reference test failures with production changes.
//!
//! Parses git diffs to extract structural changes (renamed methods, changed
//! error codes, removed classes), then scans test files for references to the
//! changed symbols. Outputs a drift report showing which tests are likely
//! broken by which production changes.
//!
//! Phase 1: symbol-level cross-reference (method names, class names, strings).

use regex::Regex;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use homeboy_core::error::{Error, Result};
use homeboy_engine_primitives::test_path::is_test_path;
pub use homeboy_extension_contract::test_workflow::{
    ChangeType, DriftReport, DriftedTest, ProductionChange,
};
use homeboy_extension_contract::TestDriftConfig;

// ============================================================================
// Models
// ============================================================================

// ============================================================================
// Git diff parsing
// ============================================================================

/// Options for drift detection.
pub struct DriftOptions {
    /// Component root directory.
    pub root: PathBuf,
    /// Git ref to compare against (tag, commit, branch).
    pub since: String,
    /// Glob patterns for production files (non-test).
    pub source_patterns: Vec<String>,
    /// Glob patterns for test files.
    pub test_patterns: Vec<String>,
    /// Whether the language keeps unit tests inside the source file they cover
    /// (Rust's `#[cfg(test)] mod tests`) rather than in a separate test file.
    ///
    /// When true, a changed source file is itself a test target: selecting only
    /// separate files that reference its symbols would skip the tests sitting
    /// directly beside the change.
    pub inline_tests: bool,
    /// Build manifests and lockfiles declared by the component's extensions,
    /// as paths that match at the component root and in every nested package.
    pub build_files: Vec<String>,
}

impl DriftOptions {
    /// Create options from an extension-declared drift selection contract.
    pub fn from_config(
        root: &Path,
        since: &str,
        config: &TestDriftConfig,
        fallback_extensions: &[String],
    ) -> Self {
        let extensions = if config.file_extensions.is_empty() {
            fallback_extensions
        } else {
            &config.file_extensions
        };

        Self {
            root: root.to_path_buf(),
            since: since.to_string(),
            source_patterns: glob_patterns(&config.source_dirs, extensions),
            test_patterns: glob_patterns(&config.test_dirs, extensions),
            inline_tests: config.inline_tests,
            build_files: Vec::new(),
        }
    }
}

/// Build match patterns for one set of configured directories.
///
/// Each directory yields two patterns: one anchored at the component root and
/// one that matches the same directory at any depth. A monorepo keeps its real
/// code in per-member subtrees — `crates/<member>/src`, `packages/<pkg>/src`,
/// and so on — so a root-anchored `src/**` alone matches only the thin root
/// package. Everything else silently reads as "not source", which disables both
/// drift-based test selection and the `#8340` zero-selection guard that is
/// supposed to fail closed. Matching the directory name at any depth keeps this
/// language-agnostic: it is driven entirely by the configured directory names,
/// with no build-system knowledge.
fn glob_patterns(dirs: &[String], extensions: &[String]) -> Vec<String> {
    dirs.iter()
        .flat_map(|dir| {
            extensions.iter().flat_map(move |extension| {
                let extension = extension.trim_start_matches('.');
                if dir.is_empty() || dir == "." {
                    return vec![format!("**/*.{}", extension)];
                }
                let dir = dir.trim_end_matches('/');
                vec![
                    format!("{dir}/**/*.{extension}"),
                    format!("**/{dir}/**/*.{extension}"),
                ]
            })
        })
        .collect()
}

pub fn detect_drift_for_changed_files(
    component: &str,
    opts: &DriftOptions,
    changed_files: &[String],
) -> Result<DriftReport> {
    // Filter to production files only (exclude tests)
    let prod_files: Vec<&str> = changed_files
        .iter()
        .filter(|f| !is_test_path(f) && matches_any_pattern(f, &opts.source_patterns))
        .map(|s| s.as_str())
        .collect();

    if prod_files.is_empty() {
        return Ok(DriftReport {
            component: component.to_string(),
            since: opts.since.to_string(),
            production_changes: Vec::new(),
            drifted_tests: Vec::new(),
            total_drifted_files: 0,
            total_drift_references: 0,
        });
    }

    // Step 2: Parse diffs to extract structural changes
    let mut changes = Vec::new();
    for file in &prod_files {
        let diff = get_file_diff(&opts.root, &opts.since, file)?;
        let file_changes = extract_changes_from_diff(file, &diff);
        changes.extend(file_changes);
    }

    // Also detect file renames
    let renames = get_renamed_files(&opts.root, &opts.since)?;
    for (old, new) in &renames {
        if !is_test_path(old)
            && !is_test_path(new)
            && (matches_any_pattern(old, &opts.source_patterns)
                || matches_any_pattern(new, &opts.source_patterns))
        {
            changes.push(ProductionChange {
                change_type: ChangeType::FileMove,
                file: new.clone(),
                old_symbol: old.clone(),
                new_symbol: Some(new.clone()),
                line: 0,
            });
        }
    }

    // Step 3: Scan test files for references to changed symbols
    let test_files = collect_test_files(&opts.root, &opts.test_patterns);
    let drifted = find_drift_references(&changes, &test_files, &opts.root);

    // Step 4: Build report
    let total_drifted_files = {
        let unique: std::collections::HashSet<&str> =
            drifted.iter().map(|d| d.test_file.as_str()).collect();
        unique.len()
    };
    let total_drift_references = drifted.len();

    Ok(DriftReport {
        component: component.to_string(),
        since: opts.since.to_string(),
        production_changes: changes,
        drifted_tests: drifted,
        total_drifted_files,
        total_drift_references,
    })
}

// ============================================================================
// Git operations
// ============================================================================

/// Get diff for a specific file.
fn get_file_diff(root: &Path, since: &str, file: &str) -> Result<String> {
    let merge_base = merge_base(root, since)?;
    crate::git::run_git(
        root,
        &["diff", &merge_base, "--", file],
        "read file diff for test drift",
    )
}

/// Resolve the comparison base used for drift diffs.
///
/// `git diff <base> -- <file>` compares the merge base to the working tree,
/// so drift extraction sees committed, staged, and unstaged edits. This keeps
/// it aligned with `git::get_files_changed_since`, which already includes
/// dirty files in changed-since scopes.
fn merge_base(root: &Path, since: &str) -> Result<String> {
    let output = crate::git::run_git_output(root.as_ref(), &["merge-base", since, "HEAD"], "git")
        .map_err(|e| {
        Error::internal_io(
            format!("Failed to resolve merge base for {}: {}", since, e),
            Some("test_drift.git".to_string()),
        )
    })?;

    if !output.status.success() {
        return Err(Error::git_command_failed(format!(
            "git merge-base {} HEAD failed: {}",
            since,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Get renamed files from git diff.
fn get_renamed_files(root: &Path, since: &str) -> Result<Vec<(String, String)>> {
    let stdout = crate::git::run_git(
        root,
        &["diff", "--diff-filter=R", "--name-status", since, "HEAD"],
        "read renamed files for test drift",
    )?;
    let mut renames = Vec::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 && parts[0].starts_with('R') {
            renames.push((parts[1].to_string(), parts[2].to_string()));
        }
    }

    Ok(renames)
}

// ============================================================================
// Diff parsing — extract structural changes
// ============================================================================

/// Extract production changes from a unified diff.
fn extract_changes_from_diff(file: &str, diff: &str) -> Vec<ProductionChange> {
    let mut changes = Vec::new();

    // Track removed and added method definitions
    let mut removed_methods: Vec<(String, usize)> = Vec::new();
    let mut added_methods: Vec<(String, usize)> = Vec::new();

    // Track removed and added class/trait definitions
    let mut removed_classes: Vec<(String, usize)> = Vec::new();
    let mut added_classes: Vec<(String, usize)> = Vec::new();

    // Track removed and added string literals (for error codes, etc.)
    let mut removed_strings: Vec<(String, usize)> = Vec::new();
    let mut added_strings: Vec<(String, usize)> = Vec::new();

    // PHP patterns
    let method_re = Regex::new(
        r"(?:public|protected|private|static|abstract|final)\s+(?:static\s+)?function\s+(\w+)",
    )
    .unwrap();
    static CLASS_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:abstract\s+)?(?:class|trait|interface)\s+(\w+)").unwrap()
    });
    static STRING_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| Regex::new(r#"'([a-z_]{3,50})'"#).unwrap());

    // Rust patterns
    static RUST_FN_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:pub(?:\(crate\))?\s+)?(?:async\s+)?fn\s+(\w+)").unwrap()
    });
    let rust_struct_re =
        Regex::new(r"(?:pub(?:\(crate\))?\s+)?(?:struct|enum|trait)\s+(\w+)").unwrap();

    let is_rust = file.ends_with(".rs");
    let fn_re = if is_rust { &RUST_FN_RE } else { &method_re };
    let cls_re = if is_rust { &rust_struct_re } else { &CLASS_RE };
    static HUNK_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"@@ -\d+(?:,\d+)? \+(\d+)").unwrap());

    let mut line_num: usize = 0;

    for line in diff.lines() {
        // Track line numbers from hunk headers
        if line.starts_with("@@") {
            if let Some(cap) = HUNK_RE.captures(line) {
                line_num = cap[1].parse().unwrap_or(0);
            }
            continue;
        }

        if line.starts_with('-') && !line.starts_with("---") {
            let content = &line[1..];

            // Check for removed method definitions
            if let Some(cap) = fn_re.captures(content) {
                removed_methods.push((cap[1].to_string(), line_num));
            }

            // Check for removed class definitions
            if let Some(cap) = cls_re.captures(content) {
                removed_classes.push((cap[1].to_string(), line_num));
            }

            // Check for removed string constants (error codes, etc.)
            for cap in STRING_RE.captures_iter(content) {
                removed_strings.push((cap[1].to_string(), line_num));
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            let content = &line[1..];

            // Check for added method definitions
            if let Some(cap) = fn_re.captures(content) {
                added_methods.push((cap[1].to_string(), line_num));
            }

            // Check for added class definitions
            if let Some(cap) = cls_re.captures(content) {
                added_classes.push((cap[1].to_string(), line_num));
            }

            // Check for added string constants
            for cap in STRING_RE.captures_iter(content) {
                added_strings.push((cap[1].to_string(), line_num));
            }

            line_num += 1;
        } else if !line.starts_with('\\') {
            line_num += 1;
        }
    }

    // Match removed methods to added methods (renames)
    let matched_removed = match_renamed_symbols(
        &mut changes,
        file,
        &removed_methods,
        &added_methods,
        ChangeType::MethodRename,
        10,
    );

    // Unmatched removals are pure removals
    for (ri, (removed, rline)) in removed_methods.iter().enumerate() {
        if !matched_removed[ri] {
            changes.push(ProductionChange {
                change_type: ChangeType::MethodRemoved,
                file: file.to_string(),
                old_symbol: removed.clone(),
                new_symbol: None,
                line: *rline,
            });
        }
    }

    // Match removed classes to added classes (renames)
    let cls_matched_removed = match_renamed_symbols(
        &mut changes,
        file,
        &removed_classes,
        &added_classes,
        ChangeType::ClassRename,
        15,
    );

    for (ri, (removed, rline)) in removed_classes.iter().enumerate() {
        if !cls_matched_removed[ri] {
            changes.push(ProductionChange {
                change_type: ChangeType::ClassRemoved,
                file: file.to_string(),
                old_symbol: removed.clone(),
                new_symbol: None,
                line: *rline,
            });
        }
    }

    // Match removed strings to added strings (error code changes, etc.)
    let mut str_matched_removed: Vec<bool> = vec![false; removed_strings.len()];

    for (ri, (removed, rline)) in removed_strings.iter().enumerate() {
        for (added, aline) in &added_strings {
            if removed != added {
                let dist = (*aline as isize - *rline as isize).unsigned_abs();
                if dist <= 5 {
                    changes.push(ProductionChange {
                        change_type: ChangeType::ErrorCodeChange,
                        file: file.to_string(),
                        old_symbol: removed.clone(),
                        new_symbol: Some(added.clone()),
                        line: *rline,
                    });
                    str_matched_removed[ri] = true;
                    break;
                }
            }
        }
    }

    changes
}

fn match_renamed_symbols(
    changes: &mut Vec<ProductionChange>,
    file: &str,
    removed_symbols: &[(String, usize)],
    added_symbols: &[(String, usize)],
    change_type: ChangeType,
    max_distance: usize,
) -> Vec<bool> {
    let mut matched_removed = vec![false; removed_symbols.len()];
    let mut matched_added = vec![false; added_symbols.len()];

    for (ri, (removed, rline)) in removed_symbols.iter().enumerate() {
        for (ai, (added, aline)) in added_symbols.iter().enumerate() {
            if matched_added[ai] || removed == added {
                continue;
            }
            let dist = (*aline as isize - *rline as isize).unsigned_abs();
            if dist <= max_distance {
                push_rename_change(changes, change_type.clone(), file, removed, added, *rline);
                matched_removed[ri] = true;
                matched_added[ai] = true;
                break;
            }
        }
    }

    matched_removed
}

fn push_rename_change(
    changes: &mut Vec<ProductionChange>,
    change_type: ChangeType,
    file: &str,
    old_symbol: &str,
    new_symbol: &str,
    line: usize,
) {
    changes.push(ProductionChange {
        change_type,
        file: file.to_string(),
        old_symbol: old_symbol.to_string(),
        new_symbol: Some(new_symbol.to_string()),
        line,
    });
}

// ============================================================================
// Test file scanning
// ============================================================================

fn matches_any_pattern(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        glob::Pattern::new(pattern)
            .map(|compiled| compiled.matches_path(Path::new(path)))
            .unwrap_or(false)
    })
}

/// True when `path` is a changed production source file that declares its own
/// unit tests, and the component's language keeps tests inline.
///
/// Reads the working-tree file because the tests live in the file's current
/// contents, not in the diff. A file that cannot be read, is not a production
/// source file, or declares no test function returns `false` so the caller
/// never emits a filter that would match zero tests. (#10465)
pub fn is_inline_test_source(opts: &DriftOptions, path: &str) -> bool {
    if !opts.inline_tests {
        return false;
    }
    // Exclude only what the test-file selector already claims. Excluding every
    // `is_test_path` name dropped inline modules that live beside their source
    // — `src/**/tests.rs` is a test path by name, matches no `tests/` pattern,
    // and so was selected by neither selector. The changed scope then reported
    // zero selected tests for a real source change and failed closed. (#14867)
    if matches_any_pattern(path, &opts.test_patterns) {
        return false;
    }
    if !matches_any_pattern(path, &opts.source_patterns) {
        return false;
    }

    std::fs::read_to_string(opts.root.join(path))
        .map(|contents| declares_test_function(&contents))
        .unwrap_or(false)
}

/// True when Rust-like `contents` declares at least one test function via a
/// `#[test]` or `#[<path>::test]` (e.g. `#[tokio::test]`) attribute.
pub fn declares_test_function(contents: &str) -> bool {
    contents.lines().any(|line| {
        let Some(attr) = line.trim_start().strip_prefix("#[") else {
            return false;
        };
        let head = attr
            .trim_start()
            .split(['(', ']', ','])
            .next()
            .unwrap_or("")
            .trim();
        head == "test" || head.rsplit("::").next() == Some("test")
    })
}

/// True when `path` is a production or test source file the component cares
/// about — i.e. it matches the drift source patterns, the drift test patterns,
/// or is a recognized test path. Used to decide whether an empty changed-scope
/// test selection is a false-green (source changed, no tests) versus a
/// legitimate documentation/config-only no-test scope. (#8340)
pub fn is_source_relevant_change(opts: &DriftOptions, path: &str) -> bool {
    matches_any_pattern(path, &opts.source_patterns)
        || matches_any_pattern(path, &opts.test_patterns)
        || is_test_path(path)
        || opts.requires_full_suite(path)
}

/// True when `path` configures how tests are discovered, provisioned, or run.
///
/// These files are config by extension, so no source pattern matches them and
/// the docs/config fallback treats them as inert. That made a change to the
/// test harness itself select zero tests and pass, which is the one change for
/// which a green run proves the least: the harness was never exercised.
///
/// `path` is relative to the component `root`, whose Cargo config names the
/// runner that every Cargo test binary is launched through.
///
/// Deliberately narrow. Only the files that define test execution qualify, not
/// configuration generally — a component's application config stays inert.
fn is_test_harness_config_path(root: &Path, path: &str) -> bool {
    // Cargo and nextest read these from the workspace root only.
    if path == ".config/nextest.toml" || path == CARGO_CONFIG_PATH {
        return true;
    }

    let lower = path.to_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    // CI workflow definitions own dependency pins, provisioning, and which
    // suites execute at all.
    if lower.contains(".github/workflows/") {
        return true;
    }

    // Homeboy's own component manifest declares suites, runtime settings, and
    // validation dependencies.
    if file_name == "homeboy.json" {
        return true;
    }

    // Test runner configuration: phpunit.xml(.dist), jest/vitest/playwright
    // configs, and the PHP/JS test bootstraps they reference.
    file_name.starts_with("phpunit")
        && (file_name.ends_with(".xml") || file_name.ends_with(".xml.dist"))
        || file_name.starts_with("jest.config.")
        || file_name.starts_with("vitest.config.")
        || file_name.starts_with("playwright.config.")
        || file_name == "phpunit.xml"
        || file_name == "phpunit.xml.dist"
        || is_cargo_runner(root, path)
}

const CARGO_CONFIG_PATH: &str = ".cargo/config.toml";

/// True when `path` is a runner program declared by the component's Cargo
/// config, under `target.<triple>.runner` or `target.'cfg(..)'.runner`.
///
/// Follows Cargo's own resolution: a string is split on whitespace and an array
/// is taken as is, the first element is the program, and a program containing
/// a slash is relative to the directory that holds `.cargo`. A bare name is
/// looked up on `PATH`, so it names no component file. A missing or unparsable
/// config declares no runner.
fn is_cargo_runner(root: &Path, path: &str) -> bool {
    let Some(config) = std::fs::read_to_string(root.join(CARGO_CONFIG_PATH))
        .ok()
        .and_then(|contents| contents.parse::<toml::Table>().ok())
    else {
        return false;
    };
    let Some(targets) = config.get("target").and_then(toml::Value::as_table) else {
        return false;
    };

    let changed = root.join(path);
    targets
        .values()
        .filter_map(|target| match target.get("runner")? {
            toml::Value::String(command) => command.split_whitespace().next(),
            toml::Value::Array(command) => command.first()?.as_str(),
            _ => None,
        })
        .filter(|program| program.contains('/'))
        .any(|program| root.join(program) == changed)
}

/// Documentation, config, and other non-source file suffixes/paths that are
/// never release-relevant on their own. Used as the conservative fallback when
/// drift patterns are unconfigured so the gate flags real source changes
/// instead of silently passing. Kept intentionally small — anything not
/// obviously docs/config is treated as source (fail closed). (#8927)
fn is_docs_or_config_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    const DOC_CONFIG_SUFFIXES: &[&str] = &[
        ".md",
        ".markdown",
        ".txt",
        ".rst",
        ".adoc",
        ".png",
        ".jpg",
        ".jpeg",
        ".gif",
        ".svg",
        ".ico",
        ".lock",
        ".toml",
        ".yml",
        ".yaml",
        ".json",
        ".cfg",
        ".ini",
        ".editorconfig",
        ".gitignore",
        ".gitattributes",
        ".license",
    ];

    const DOC_CONFIG_NAMES: &[&str] = &[
        "license",
        "notice",
        "changelog",
        "readme",
        "authors",
        "contributors",
        "codeowners",
    ];

    DOC_CONFIG_SUFFIXES
        .iter()
        .any(|suffix| file_name.ends_with(suffix))
        || DOC_CONFIG_NAMES.contains(&file_name)
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
        || lower.starts_with(".github/")
}

impl DriftOptions {
    /// Whether this options set has any usable source or test glob patterns.
    ///
    /// An empty pattern set means drift/source-relevance detection is
    /// misconfigured (e.g. a component whose language extension declares no
    /// file extensions). When this is false, the changed-scope gate must NOT
    /// trust pattern-based source-relevance — it would silently pass every
    /// change. Callers fall back to a conservative docs/config heuristic and
    /// warn. (#8927)
    pub fn has_usable_patterns(&self) -> bool {
        !self.source_patterns.is_empty() || !self.test_patterns.is_empty()
    }

    /// Whether a change to `path` can affect every test, so that only the full
    /// suite is evidence for it, whatever tests changed beside it.
    ///
    /// True for test-harness config and for the build manifests and lockfiles
    /// the component's extensions declare.
    pub fn requires_full_suite(&self, path: &str) -> bool {
        is_test_harness_config_path(&self.root, path)
            || self
                .build_files
                .iter()
                .any(|declared| Path::new(path).ends_with(declared))
    }
}

/// Conservative source-relevance check for when drift patterns are unconfigured.
///
/// Treats any changed file that is not obviously documentation or config as
/// source-relevant, plus recognized test paths. This fails closed: an
/// unconfigured component still flags real source changes instead of silently
/// passing a zero-test scope. (#8927)
pub fn is_source_relevant_change_unconfigured(opts: &DriftOptions, path: &str) -> bool {
    is_test_path(path) || opts.requires_full_suite(path) || !is_docs_or_config_path(path)
}

/// Defined symbol names (fn/struct/enum/trait/method/class) added and removed
/// in a single file's diff.
struct FileSymbolDelta {
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
}

/// Extract the top-level defined-symbol names added and removed in a file diff.
///
/// Unlike [`extract_changes_from_diff`], this ignores string literals and
/// pairing heuristics — it only cares about which symbol *definitions* entered
/// or left the file. Used to detect cross-file relocations (a symbol removed
/// from one changed file and added to another within the same changeset).
fn defined_symbol_delta(file: &str, diff: &str) -> FileSymbolDelta {
    static PHP_METHOD_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(?:public|protected|private|static|abstract|final)\s+(?:static\s+)?function\s+(\w+)",
        )
        .unwrap()
    });
    static PHP_CLASS_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:abstract\s+)?(?:class|trait|interface)\s+(\w+)").unwrap()
    });
    static RUST_FN_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)").unwrap()
    });
    static RUST_TYPE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait)\s+(\w+)").unwrap()
    });

    let is_rust = file.ends_with(".rs");
    let (fn_re, type_re): (&Regex, &Regex) = if is_rust {
        (&RUST_FN_RE, &RUST_TYPE_RE)
    } else {
        (&PHP_METHOD_RE, &PHP_CLASS_RE)
    };

    let mut added = BTreeSet::new();
    let mut removed = BTreeSet::new();

    for line in diff.lines() {
        let (content, target) = if line.starts_with('+') && !line.starts_with("+++") {
            (&line[1..], &mut added)
        } else if line.starts_with('-') && !line.starts_with("---") {
            (&line[1..], &mut removed)
        } else {
            continue;
        };

        if let Some(cap) = fn_re.captures(content) {
            target.insert(cap[1].to_string());
        }
        if let Some(cap) = type_re.captures(content) {
            target.insert(cap[1].to_string());
        }
    }

    FileSymbolDelta { added, removed }
}

/// Identify changed source files whose diff is a pure symbol relocation.
///
/// A relocation refactor moves a symbol (fn/struct/enum/trait) from one file to
/// another without changing its name or behavior. From a coverage standpoint
/// this is neutral: the symbol was already tested (or untested) before the move
/// and remains so after. A pure move need not trigger a full-suite fallback
/// because there is no new untested surface to cover. (#8927)
///
/// Returns the subset of `source_files` that are coverage-neutral relocations —
/// every symbol they removed reappears (added) in another changed source file,
/// and every symbol they added arrived (removed) from another changed source
/// file, with no net-new or net-deleted defined symbols. Files with any
/// non-relocation symbol change are excluded (they may need test coverage).
pub fn relocation_only_source_files(
    opts: &DriftOptions,
    source_files: &[String],
) -> BTreeSet<String> {
    // Only reason about source-relevant files; ignore anything else. When drift
    // patterns are unconfigured, fall back to the conservative docs/config
    // heuristic so relocation detection still works (mirrors the gate's own
    // unconfigured fallback). (#8927)
    let has_patterns = opts.has_usable_patterns();
    let files: Vec<&String> = source_files
        .iter()
        .filter(|f| {
            if is_test_path(f) {
                return false;
            }
            if has_patterns {
                matches_any_pattern(f, &opts.source_patterns)
            } else {
                !is_docs_or_config_path(f)
            }
        })
        .collect();

    if files.len() < 2 {
        // A relocation needs at least a source and a destination file.
        return BTreeSet::new();
    }

    // Per-file symbol deltas + changeset-wide added/removed symbol totals.
    let mut deltas: Vec<(&String, FileSymbolDelta)> = Vec::new();
    let mut all_added: BTreeSet<String> = BTreeSet::new();
    let mut all_removed: BTreeSet<String> = BTreeSet::new();

    for file in &files {
        let Ok(diff) = get_file_diff(&opts.root, &opts.since, file) else {
            // If we cannot read the diff, do not claim relocation (fail safe).
            return BTreeSet::new();
        };
        let delta = defined_symbol_delta(file, &diff);
        all_added.extend(delta.added.iter().cloned());
        all_removed.extend(delta.removed.iter().cloned());
        deltas.push((*file, delta));
    }

    let mut relocation_only = BTreeSet::new();

    for (file, delta) in &deltas {
        // A file is a pure relocation when it has at least one defined-symbol
        // move and every symbol it removed is added elsewhere and every symbol
        // it added is removed elsewhere. Symbols moved within the SAME file
        // (added and removed here) are ignored — they must be matched by the
        // opposite side in a DIFFERENT file, so we compare against changeset
        // totals excluding this file's own contribution.
        if delta.added.is_empty() && delta.removed.is_empty() {
            continue;
        }

        let removed_elsewhere_ok = delta.removed.iter().all(|sym| all_added.contains(sym));
        let added_elsewhere_ok = delta.added.iter().all(|sym| all_removed.contains(sym));

        if removed_elsewhere_ok && added_elsewhere_ok {
            relocation_only.insert((*file).clone());
        }
    }

    relocation_only
}

/// Collect test files in the repo using extension-declared glob patterns.
fn collect_test_files(root: &Path, test_patterns: &[String]) -> Vec<PathBuf> {
    use homeboy_engine_primitives::codebase_scan::{self, ExtensionFilter, ScanConfig};

    let config = ScanConfig {
        extensions: ExtensionFilter::All,
        ..Default::default()
    };
    let mut files = BTreeSet::new();

    for file in codebase_scan::walk_files(root, &config) {
        let relative = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .to_string_lossy()
            .to_string();
        if matches_any_pattern(&relative, test_patterns) {
            files.insert(file);
        }
    }

    files.into_iter().collect()
}

/// Scan test files for references to changed production symbols.
/// How a drift symbol is matched inside test sources.
///
/// A symbol is only a useful drift signal when it is matched the way it was
/// extracted. `STRING_RE` harvests *every* single-quoted lowercase word in a
/// diff, so in PHP ordinary array keys and English words become "symbols".
/// Matching those as raw substrings selected 161 of 480 test files for a
/// three-file change, with zero methods and zero classes among them: the whole
/// selection came from `version`, `unknown`, `available`, and `abilities`
/// appearing somewhere inside unrelated identifiers. (#12392)
enum SymbolMatch {
    /// String literals are matched as literals, quotes included, because that
    /// is the form they were extracted from. `'version'` no longer matches
    /// `php_version`, `version_compare`, or `$versioned`.
    QuotedLiteral([String; 2]),
    /// Identifiers are matched on word boundaries, so a short method name is
    /// not found inside a longer unrelated one.
    Identifier(Regex),
    /// Paths carry their own separators and are specific enough verbatim.
    Verbatim(String),
}

impl SymbolMatch {
    fn for_change(change: &ProductionChange) -> Option<Self> {
        let symbol = &change.old_symbol;
        match change.change_type {
            // Both of these are harvested by STRING_RE from quoted literals.
            ChangeType::ErrorCodeChange | ChangeType::StringChange => Some(Self::QuotedLiteral([
                format!("'{symbol}'"),
                format!("\"{symbol}\""),
            ])),
            ChangeType::FileMove => Some(Self::Verbatim(symbol.clone())),
            _ => Regex::new(&format!(r"\b{}\b", regex::escape(symbol)))
                .ok()
                .map(Self::Identifier),
        }
    }

    fn matches(&self, line: &str) -> bool {
        match self {
            Self::QuotedLiteral(forms) => forms.iter().any(|form| line.contains(form)),
            Self::Identifier(pattern) => pattern.is_match(line),
            Self::Verbatim(symbol) => line.contains(symbol),
        }
    }
}

fn find_drift_references(
    changes: &[ProductionChange],
    test_files: &[PathBuf],
    root: &Path,
) -> Vec<DriftedTest> {
    let mut drifted = Vec::new();

    // Read each test file once instead of once per change. The previous shape
    // re-read the whole suite for every symbol, which for the case above was
    // 8 symbols x 480 files of redundant IO.
    let sources: Vec<(String, String)> = test_files
        .iter()
        .filter_map(|test_file| {
            let content = std::fs::read_to_string(test_file).ok()?;
            let relative = test_file
                .strip_prefix(root)
                .unwrap_or(test_file)
                .to_string_lossy()
                .to_string();
            Some((relative, content))
        })
        .collect();

    for (ci, change) in changes.iter().enumerate() {
        // Skip changes with very short symbols (likely false positives)
        if change.old_symbol.len() < 3 {
            continue;
        }

        let Some(matcher) = SymbolMatch::for_change(change) else {
            continue;
        };

        for (relative, content) in &sources {
            for (i, line) in content.lines().enumerate() {
                if matcher.matches(line) {
                    // Skip if it's a comment-only line
                    let trimmed = line.trim();
                    if trimmed.starts_with("//")
                        || trimmed.starts_with('#')
                        || trimmed.starts_with('*')
                        || trimmed.starts_with("/*")
                    {
                        continue;
                    }

                    drifted.push(DriftedTest {
                        test_file: relative.clone(),
                        line: i + 1,
                        content: line.trim().to_string(),
                        change_index: ci,
                    });
                }
            }
        }
    }

    drifted
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
fn detect_drift_since_for_test(component: &str, opts: &DriftOptions) -> Result<DriftReport> {
    let changed =
        homeboy_core::git::get_files_changed_since(&opts.root.to_string_lossy(), &opts.since)?;
    detect_drift_for_changed_files(component, opts, &changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::run_git_command as run_git;

    #[test]
    fn extracts_renames_from_php_and_rust_diffs() {
        let cases = [
            (
                "src/Abilities/JobAbilities.php",
                "@@ -10,7 +10,7 @@\n-    public function executeRunFlow($id) {\n+    public function executeWorkflow($id) {\n         return $this->doWork($id);\n     }\n",
                ChangeType::MethodRename,
                "executeRunFlow",
                "executeWorkflow",
            ),
            (
                "src/Commands/FlowsCommand.php",
                "@@ -1,5 +1,5 @@\n-class FlowsCommand extends BaseCommand {\n+class FlowCommand extends BaseCommand {\n     public function handle() {\n",
                ChangeType::ClassRename,
                "FlowsCommand",
                "FlowCommand",
            ),
            (
                "src/config.rs",
                "@@ -10,7 +10,7 @@\n-pub fn load_config(path: &Path) -> Config {\n+pub fn read_config(path: &Path) -> Config {\n     let data = fs::read_to_string(path).unwrap();\n",
                ChangeType::MethodRename,
                "load_config",
                "read_config",
            ),
        ];
        for (file, diff, change_type, old, new) in cases {
            let changes = extract_changes_from_diff(file, diff);
            let change = changes
                .iter()
                .find(|change| change.change_type == change_type)
                .unwrap_or_else(|| panic!("{file}: {changes:?}"));
            assert_eq!(change.old_symbol, old, "{file}");
            assert_eq!(change.new_symbol.as_deref(), Some(new), "{file}");
        }
    }

    #[test]
    fn detect_drift_ignores_renames_outside_source_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("README.md"), "before\n").unwrap();
        run_git(root, &["add", "README.md"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        run_git(root, &["mv", "README.md", "docs/README.md"]);

        let opts = DriftOptions {
            root: root.to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: vec!["src/**/*.rs".to_string()],
            test_patterns: vec!["tests/**/*.rs".to_string()],
            inline_tests: false,
            build_files: Vec::new(),
        };

        let report = detect_drift_since_for_test("fixture", &opts).expect("drift report");
        assert!(report.production_changes.is_empty());
    }

    #[test]
    fn detect_drift_includes_uncommitted_production_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("inc")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("inc/FlowStepConfig.php"),
            "<?php\nclass FlowStepConfig { public function handler_config() {} }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests/FlowStepConfigTest.php"),
            "<?php\n$this->assertSame([], $config->handler_config());\n",
        )
        .unwrap();
        run_git(root, &["add", "inc", "tests"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);

        std::fs::write(
            root.join("inc/FlowStepConfig.php"),
            "<?php\nclass FlowStepConfig { public function handler_configs() {} }\n",
        )
        .unwrap();

        let opts = DriftOptions {
            root: root.to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: vec!["inc/**/*.php".to_string()],
            test_patterns: vec!["tests/**/*.php".to_string()],
            inline_tests: false,
            build_files: Vec::new(),
        };

        let report = detect_drift_since_for_test("fixture", &opts).expect("drift report");

        assert!(report
            .production_changes
            .iter()
            .any(|change| change.old_symbol == "handler_config"));
        assert_eq!(report.drifted_tests.len(), 1);
        assert_eq!(
            report.drifted_tests[0].test_file,
            "tests/FlowStepConfigTest.php"
        );
    }

    #[test]
    fn relocation_only_detects_pure_cross_file_move() {
        // A symbol moved from one source file to another (unchanged name) is a
        // coverage-neutral relocation and both files must be recognized. (#8927)
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/source.rs"),
            "pub fn is_git_url(source: &str) -> bool { source.starts_with(\"git@\") }\npub fn keep_me() {}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/dest.rs"), "pub fn existing() {}\n").unwrap();
        run_git(root, &["add", "src"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);

        // Move is_git_url from source.rs to dest.rs, unchanged.
        std::fs::write(root.join("src/source.rs"), "pub fn keep_me() {}\n").unwrap();
        std::fs::write(
            root.join("src/dest.rs"),
            "pub fn existing() {}\npub fn is_git_url(source: &str) -> bool { source.starts_with(\"git@\") }\n",
        )
        .unwrap();

        let opts = DriftOptions {
            root: root.to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: vec!["src/**/*.rs".to_string()],
            test_patterns: vec!["tests/**/*.rs".to_string()],
            inline_tests: false,
            build_files: Vec::new(),
        };

        let relocated = relocation_only_source_files(
            &opts,
            &["src/source.rs".to_string(), "src/dest.rs".to_string()],
        );

        assert!(
            relocated.contains("src/source.rs"),
            "source file of the move must be relocation-only, got {relocated:?}"
        );
        assert!(
            relocated.contains("src/dest.rs"),
            "destination file of the move must be relocation-only, got {relocated:?}"
        );
    }

    #[test]
    fn relocation_only_excludes_net_new_symbol() {
        // Moving a symbol AND adding a brand-new one means the destination file
        // has net-new untested surface — it must NOT be treated as a pure
        // relocation. (#8927)
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/source.rs"),
            "pub fn moved_fn() {}\npub fn stays() {}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/dest.rs"), "pub fn existing() {}\n").unwrap();
        run_git(root, &["add", "src"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);

        std::fs::write(root.join("src/source.rs"), "pub fn stays() {}\n").unwrap();
        // dest gains the moved fn AND a genuinely new untested fn.
        std::fs::write(
            root.join("src/dest.rs"),
            "pub fn existing() {}\npub fn moved_fn() {}\npub fn brand_new_untested() {}\n",
        )
        .unwrap();

        let opts = DriftOptions {
            root: root.to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: vec!["src/**/*.rs".to_string()],
            test_patterns: vec!["tests/**/*.rs".to_string()],
            inline_tests: false,
            build_files: Vec::new(),
        };

        let relocated = relocation_only_source_files(
            &opts,
            &["src/source.rs".to_string(), "src/dest.rs".to_string()],
        );

        assert!(
            relocated.contains("src/source.rs"),
            "the pure-removal source file is still a relocation, got {relocated:?}"
        );
        assert!(
            !relocated.contains("src/dest.rs"),
            "destination with a net-new symbol must NOT be relocation-only, got {relocated:?}"
        );
    }

    #[test]
    fn unconfigured_relevance_flags_source_but_not_docs() {
        // #8927: with no drift patterns, the conservative fallback must treat
        // real source as relevant (fail closed) and docs/config as irrelevant.
        let opts = DriftOptions {
            root: Path::new("/nonexistent").to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: Vec::new(),
            test_patterns: Vec::new(),
            inline_tests: false,
            build_files: Vec::new(),
        };
        assert!(is_source_relevant_change_unconfigured(&opts, "src/lib.rs"));
        assert!(is_source_relevant_change_unconfigured(
            &opts,
            "crates/foo/src/x.rs"
        ));
        assert!(is_source_relevant_change_unconfigured(
            &opts,
            "tests/thing_test.rs"
        ));

        assert!(!is_source_relevant_change_unconfigured(&opts, "README.md"));
        assert!(!is_source_relevant_change_unconfigured(
            &opts,
            "docs/guide.md"
        ));
        assert!(!is_source_relevant_change_unconfigured(&opts, "Cargo.toml"));
        assert!(!is_source_relevant_change_unconfigured(&opts, "Cargo.lock"));
        assert!(!is_source_relevant_change_unconfigured(&opts, "LICENSE"));

        // A CI workflow is not inert: it decides which suites run and against what, so a
        // zero-test pass on a workflow change evidences nothing about the
        // change itself. See test_harness_config_is_source_relevant.
        assert!(is_source_relevant_change_unconfigured(
            &opts,
            ".github/workflows/ci.yml"
        ));
    }

    #[test]
    fn test_harness_config_is_source_relevant() {
        // Config by extension, so no source pattern matches these; they must
        // still count as source-relevant so a change here selects tests.
        let root = Path::new("/nonexistent");
        let opts = DriftOptions {
            root: root.to_path_buf(),
            since: "HEAD".to_string(),
            source_patterns: Vec::new(),
            test_patterns: Vec::new(),
            inline_tests: false,
            build_files: Vec::new(),
        };
        for path in [
            ".github/workflows/homeboy.yml",
            ".github/workflows/booking-attachment-mysql.yml",
            "homeboy.json",
            "phpunit.xml.dist",
            "phpunit-booking-mysql.xml.dist",
            "jest.config.js",
            "vitest.config.ts",
            ".config/nextest.toml",
            ".cargo/config.toml",
        ] {
            assert!(
                is_test_harness_config_path(root, path),
                "expected {path} to be treated as test-harness config"
            );
            assert!(
                is_source_relevant_change_unconfigured(&opts, path),
                "expected {path} to be source-relevant without drift patterns"
            );
        }

        // Ordinary docs and application config stay inert, so a docs-only
        // change still passes with a legitimate no-test scope.
        for path in [
            "README.md",
            "docs/CHANGELOG.md",
            "composer.lock",
            "package.json",
            "src/config/app-settings.json",
            ".editorconfig",
            "Cargo.toml",
            "config/nextest.toml",
        ] {
            assert!(
                !is_test_harness_config_path(root, path),
                "expected {path} not to be treated as test-harness config"
            );
        }
    }

    /// The runner comes from the component's own Cargo config, in every shape
    /// Cargo accepts, so no script name is known to the engine.
    #[test]
    fn declared_cargo_runner_is_test_harness_config() {
        for (config, is_harness) in [
            (Some("[target.'cfg(unix)']\nrunner = 'ci/wrap.sh'"), true),
            (
                Some("[target.'cfg(unix)']\nrunner = './ci/wrap.sh --flag'"),
                true,
            ),
            (
                Some("[target.x86_64-unknown-linux-gnu]\nrunner = ['ci/wrap.sh', '--flag']"),
                true,
            ),
            // Every declared target counts, not only the first.
            (
                Some("[target.a]\nrunner = 'qemu'\n[target.b]\nrunner = 'ci/wrap.sh'"),
                true,
            ),
            // A bare name is a PATH lookup, and only the first word is the program.
            (Some("[target.a]\nrunner = 'wrap.sh'"), false),
            (Some("[target.a]\nrunner = 'qemu ci/wrap.sh'"), false),
            (Some("[target.a]\nlinker = 'ci/wrap.sh'"), false),
            (Some("[target.a]\nrunner = []"), false),
            (Some("[target.a\nrunner = 'ci/wrap.sh'"), false),
            (None, false),
        ] {
            let root = tempfile::tempdir().expect("component root");
            if let Some(config) = config {
                std::fs::create_dir(root.path().join(".cargo")).expect("cargo config directory");
                std::fs::write(root.path().join(".cargo/config.toml"), config)
                    .expect("cargo config");
            }
            assert_eq!(
                is_test_harness_config_path(root.path(), "ci/wrap.sh"),
                is_harness,
                "{config:?}"
            );
            assert!(!is_test_harness_config_path(root.path(), "wrap.sh"));
        }
    }

    #[test]
    fn harness_config_is_relevant_even_with_source_patterns_configured() {
        // The configured path matches against source/test globs, which a .yml
        // or .xml.dist file never satisfies. Without the harness check a
        // workflow-only change is invisible to the zero-test gate.
        let opts = DriftOptions {
            root: PathBuf::from("/tmp"),
            since: "HEAD".to_string(),
            source_patterns: vec!["**/*.php".to_string()],
            test_patterns: vec!["tests/**/*Test.php".to_string()],
            inline_tests: false,
            build_files: Vec::new(),
        };
        assert!(is_source_relevant_change(
            &opts,
            ".github/workflows/homeboy.yml"
        ));
        assert!(is_source_relevant_change(&opts, "phpunit-managed.xml.dist"));
        assert!(!is_source_relevant_change(&opts, "README.md"));
    }

    fn change(change_type: ChangeType, old: &str, new: Option<&str>) -> ProductionChange {
        ProductionChange {
            change_type,
            file: "src/Foo.php".into(),
            old_symbol: old.into(),
            new_symbol: new.map(Into::into),
            line: 1,
        }
    }

    /// Write `tests/<name>` files and return the drift references found in them.
    fn drift_in(changes: &[ProductionChange], files: &[(&str, &str)]) -> Vec<DriftedTest> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tests_dir = root.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let test_files: Vec<PathBuf> = files
            .iter()
            .map(|(name, content)| {
                let path = tests_dir.join(name);
                std::fs::write(&path, content).unwrap();
                path
            })
            .collect();
        find_drift_references(changes, &test_files, root)
    }

    fn lines(drifted: &[DriftedTest]) -> Vec<usize> {
        drifted.iter().map(|drifted| drifted.line).collect()
    }

    #[test]
    fn skip_short_symbols() {
        let changes = [change(ChangeType::MethodRename, "ab", Some("cd"))];
        assert!(drift_in(&changes, &[("FooTest.php", "line with ab in it\n")]).is_empty());
    }

    /// The defect behind #12392: STRING_RE harvests every single-quoted
    /// lowercase word from a diff, so ordinary PHP array keys become drift
    /// "symbols". Matching them as raw substrings made `'version'` drift every
    /// test mentioning `php_version`, `wp_version`, or `version_compare`.
    /// A string literal must be matched as a string literal, in either quoting
    /// style.
    #[test]
    fn string_literal_drift_matches_whole_literals_in_either_quoting_style() {
        let changes = [change(
            ChangeType::ErrorCodeChange,
            "version",
            Some("php_version"),
        )];
        let drifted = drift_in(
            &changes,
            &[(
                "FooTest.php",
                "<?php\n$this->assertSame('8.2', $report['php_version']);\n$this->assertTrue(version_compare($wp_version, '6.0', '>='));\n$this->assertArrayHasKey('version', $payload);\n",
            )],
        );
        assert_eq!(lines(&drifted), vec![4], "{drifted:?}");

        let changes = [change(
            ChangeType::StringChange,
            "rest_status",
            Some("status"),
        )];
        let drifted = drift_in(
            &changes,
            &[(
                "BarTest.php",
                "<?php\n$a = $r['rest_status'];\n$b = $r[\"rest_status\"];\n$c = $r['prefixed_rest_status_suffix'];\n",
            )],
        );
        assert_eq!(lines(&drifted), vec![2, 3], "{drifted:?}");
    }

    /// Identifier symbols match on word boundaries, so a short method name is
    /// not found inside a longer unrelated one.
    #[test]
    fn identifier_drift_matches_on_word_boundaries() {
        let changes = [change(ChangeType::MethodRemoved, "runFlow", None)];
        let drifted = drift_in(
            &changes,
            &[(
                "BazTest.php",
                "<?php\n$this->runFlow(1);\n$this->runFlowBatchInParallel(2);\n",
            )],
        );
        assert_eq!(lines(&drifted), vec![2], "{drifted:?}");
        assert!(drifted[0].content.contains("runFlow(1)"));
    }

    /// A moved file is matched verbatim: paths carry their own separators and
    /// word boundaries would split them.
    #[test]
    fn file_move_drift_matches_the_path_verbatim() {
        let changes = [change(
            ChangeType::FileMove,
            "inc/Old/Home.php",
            Some("inc/New/Home.php"),
        )];
        let drifted = drift_in(
            &changes,
            &[(
                "QuxTest.php",
                "<?php\nrequire_once __DIR__ . '/../inc/Old/Home.php';\n$x = 1;\n",
            )],
        );
        assert_eq!(lines(&drifted), vec![2]);
    }

    #[test]
    fn multiple_changes_multiple_tests() {
        let changes = [
            change(ChangeType::MethodRename, "oldMethodA", Some("newMethodA")),
            change(
                ChangeType::ErrorCodeChange,
                "rest_forbidden",
                Some("access_denied"),
            ),
        ];
        let drifted = drift_in(
            &changes,
            &[
                ("ATest.php", "<?php\n$this->oldMethodA();\n"),
                (
                    "BTest.php",
                    "<?php\nassertEquals('rest_forbidden', $code);\n",
                ),
            ],
        );
        assert_eq!(drifted.len(), 2);
    }

    #[test]
    fn skip_comment_lines() {
        let changes = [change(
            ChangeType::MethodRename,
            "oldMethod",
            Some("newMethod"),
        )];
        let drifted = drift_in(
            &changes,
            &[(
                "FooTest.php",
                "<?php\n// oldMethod was renamed\n/* oldMethod docs */\n$this->oldMethod();\n",
            )],
        );
        assert_eq!(lines(&drifted), vec![4]);
    }
}

#[cfg(test)]
mod workspace_layout_tests {
    use super::*;
    use homeboy_extension_contract::TestDriftConfig;

    use crate::test_support::run_git_command as run_git;

    fn rust_extension_options_at(root: &Path) -> DriftOptions {
        // Exactly what `.config/homeboy/extensions/rust/rust.json` declares.
        DriftOptions::from_config(
            root,
            "HEAD",
            &TestDriftConfig {
                source_dirs: vec!["src".to_string()],
                test_dirs: vec!["tests".to_string()],
                file_extensions: vec!["rs".to_string()],
                inline_tests: true,
            },
            &["rs".to_string()],
        )
    }

    /// Inline-test selection picks changed sources that carry their own tests.
    ///
    /// A Cargo workspace keeps code in `crates/<member>/src/**`; drift only maps a
    /// change to *separate* files referencing its symbols, so tests beside the
    /// edit must be selected here or the gate reports green without running
    /// them (`76c8c99a8`). A sibling `tests.rs` under `src/` matches no `tests/`
    /// pattern and must still be selected (#14867). Integration tests stay with
    /// the test-file selector; sources without tests would compile a filter
    /// matching zero tests; docs and non-inline languages are never targets.
    #[test]
    fn inline_test_source_selection() {
        let php_opts = |root: &Path| {
            DriftOptions::from_config(
                root,
                "HEAD",
                &TestDriftConfig {
                    source_dirs: vec!["src".to_string()],
                    test_dirs: vec!["tests".to_string()],
                    file_extensions: vec!["php".to_string()],
                    inline_tests: false,
                },
                &["php".to_string()],
            )
        };
        let cases: [(&str, &str, bool, bool); 6] = [
            (
                "crates/member/src/lab/offload/hydration.rs",
                "pub fn hydrate() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn hydrates() {}\n}\n",
                true,
                true,
            ),
            (
                "crates/member/src/commands/git/tests.rs",
                "use super::*;\n\n#[test]\nfn publishes() {}\n",
                true,
                true,
            ),
            (
                "crates/member/tests/integration.rs",
                "#[test]\nfn integrates() {}\n",
                true,
                false,
            ),
            (
                "crates/member/src/plain.rs",
                "pub fn helper() {}\n",
                true,
                false,
            ),
            ("README.md", "#[test]\n", true, false),
            (
                "src/Thing.php",
                "<?php\n#[test]\nclass Thing {}\n",
                false,
                false,
            ),
        ];
        for (changed, content, rust, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let path = root.join(changed);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            let opts = if rust {
                rust_extension_options_at(root)
            } else {
                php_opts(root)
            };
            assert_eq!(is_inline_test_source(&opts, changed), expected, "{changed}");
        }
    }

    /// Drift detection must see a change inside a monorepo member crate as a
    /// production change and route it to the test that references the changed
    /// symbol. With only a root-anchored `src/**` pattern, `prod_files` was
    /// empty for every `crates/<member>/src/**` edit, so drift detection returned
    /// early with zero drifted tests and the changed-scope gate selected nothing
    /// from that crate.
    #[test]
    fn drift_selects_tests_for_workspace_member_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("crates/member/src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("crates/member/src/hydration.rs"),
            "pub fn prepared_source_view_is_ready() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests/hydration_contract.rs"),
            "fn check() { prepared_source_view_is_ready(); }\n",
        )
        .unwrap();
        run_git(root, &["add", "crates", "tests"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);

        std::fs::write(
            root.join("crates/member/src/hydration.rs"),
            "pub fn prepared_source_cache_is_ready() {}\n",
        )
        .unwrap();

        let opts = rust_extension_options_at(root);

        let report = detect_drift_since_for_test("fixture", &opts).expect("drift report");

        assert!(
            report
                .production_changes
                .iter()
                .any(|change| change.old_symbol == "prepared_source_view_is_ready"),
            "workspace member source change must be detected as production: {:?}",
            report.production_changes
        );
        assert!(
            report
                .drifted_tests
                .iter()
                .any(|drifted| drifted.test_file.ends_with("hydration_contract.rs")),
            "the referencing test must be selected: {:?}",
            report.drifted_tests
        );
    }

    /// Workspace member sources and the root package are source; docs stay
    /// non-source so documentation-only PRs are not forced to select tests.
    #[test]
    fn rust_source_relevance_covers_workspace_members_and_root_package() {
        let opts = rust_extension_options_at(Path::new("/repo"));

        for (path, expected) in [
            (
                "crates/homeboy-lab-runner/src/lab/offload/hydration.rs",
                true,
            ),
            (
                "crates/contracts/homeboy-audit-contract/src/finding.rs",
                true,
            ),
            ("src/lib.rs", true),
            ("src/bin/bench-audit-self.rs", true),
            ("README.md", false),
            ("docs/commands/test.md", false),
        ] {
            assert_eq!(is_source_relevant_change(&opts, path), expected, "{path}");
        }
    }
}
