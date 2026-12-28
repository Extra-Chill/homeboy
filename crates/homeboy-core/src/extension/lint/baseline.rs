//! Lint baseline — delegates to the generic `engine::baseline` primitive.
//!
//! Tracks lint findings emitted by extension sidecar JSON so CI only fails on
//! NEW findings (`id` fingerprints).

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use homeboy_core::finding::{FindingSource, HomeboyFinding};
use homeboy_core::structured_sidecar;
use homeboy_engine_primitives::baseline::{self as generic, BaselineConfig, Fingerprintable};

const BASELINE_KEY: &str = "lint";

#[cfg(test)]
#[path = "../../../../../tests/core/lint_baseline_test.rs"]
mod lint_baseline_test;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintBaselineMetadata {
    pub findings_count: usize,
}

/// The exact lint population a baseline is allowed to describe.
///
/// A changed-file run must never compare itself with an unscoped run: the
/// latter contains findings the former deliberately did not ask producers to
/// inspect. The digest is used as the persisted key while this full value is
/// returned as provenance for humans and automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LintBaselineResolution {
    Unavailable,
    /// The changed-since candidate passed without findings or a ratchet request.
    NotNeeded,
    Scoped,
    GitBase,
    /// The changed-since base could not be measured; see
    /// [`LintBaselineProvenance::base_failure`].
    BaselineInvalid,
}

/// Why a changed-since base, or some of its producers, could not be measured.
/// Paths are relative to the base checkout, which no longer exists.
#[derive(Debug, Clone, Serialize)]
pub struct LintBaseFailure {
    pub component_path: String,
    pub exit_code: i32,
    /// Producers that did not run on the base.
    pub tools: Vec<String>,
    /// One `tool: reason` line per producer that did not run. A producer's
    /// reason names its config path.
    pub causes: Vec<String>,
    /// Tail of the base run's stdout and stderr.
    pub output_tail: String,
}

impl LintBaseFailure {
    pub(super) fn summary(&self) -> String {
        format!(
            "the base's own lint config or tooling is broken, not this change; {} could not be measured on the base (exit {}): {}",
            self.component_path,
            self.exit_code,
            self.causes.join("; ")
        )
    }

    pub(super) fn message(&self) -> String {
        if self.output_tail.is_empty() {
            return self.summary();
        }
        format!(
            "{}\nBase output tail:\n{}",
            self.summary(),
            self.output_tail
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LintBaselineProvenance {
    pub baseline_key: String,
    pub compared: bool,
    pub resolution: LintBaselineResolution,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_failure: Option<LintBaseFailure>,
    pub files: Vec<String>,
    pub tools: Vec<String>,
    pub scope: String,
    pub category: Option<String>,
    pub errors_only: bool,
    pub sniffs: Option<String>,
    pub exclude_sniffs: Option<String>,
}

impl LintBaselineProvenance {
    pub fn new(
        files: Vec<String>,
        tools: Vec<String>,
        scope: impl Into<String>,
        category: Option<String>,
        errors_only: bool,
        sniffs: Option<String>,
        exclude_sniffs: Option<String>,
    ) -> Self {
        let mut files = files;
        files.sort();
        files.dedup();
        let mut tools = tools;
        tools.sort();
        tools.dedup();
        let scope = scope.into();
        let identity = serde_json::json!({
            "files": files,
            "tools": tools,
            "scope": scope,
            "category": category,
            "errors_only": errors_only,
            "sniffs": sniffs,
            "exclude_sniffs": exclude_sniffs,
        });
        let digest = homeboy_engine_primitives::content_hash::sha256_hex(
            serde_json::to_string(&identity)
                .expect("lint baseline provenance is serializable")
                .as_bytes(),
        );
        Self {
            baseline_key: format!("{BASELINE_KEY}:{digest}"),
            compared: false,
            resolution: LintBaselineResolution::Unavailable,
            base_ref: None,
            base_failure: None,
            files,
            tools,
            scope,
            category,
            errors_only,
            sniffs,
            exclude_sniffs,
        }
    }

    pub(super) fn supports_ratchet(&self) -> bool {
        self.scope == "full"
            && self.category.is_none()
            && !self.errors_only
            && self.sniffs.is_none()
            && self.exclude_sniffs.is_none()
    }
}

struct LintFingerprint<'a>(&'a HomeboyFinding);

impl Fingerprintable for LintFingerprint<'_> {
    fn fingerprint(&self) -> String {
        finding_fingerprint(self.0).to_owned()
    }

    fn description(&self) -> String {
        self.0.message.clone()
    }

    fn context_label(&self) -> String {
        format!(
            "lint:{}",
            self.0.category.as_deref().unwrap_or(self.0.tool.as_str())
        )
    }
}

pub(super) fn finding_fingerprint(finding: &HomeboyFinding) -> &str {
    finding.fingerprint.as_deref().unwrap_or(&finding.message)
}

pub type LintBaseline = generic::Baseline<LintBaselineMetadata>;
pub type BaselineComparison = generic::Comparison;

fn config(source_path: &Path, provenance: &LintBaselineProvenance) -> BaselineConfig {
    BaselineConfig::new(source_path, &provenance.baseline_key)
}

pub fn parse_findings_file(path: &Path) -> homeboy_core::error::Result<Vec<HomeboyFinding>> {
    Ok(read_findings_evidence(path)?.unwrap_or_default())
}

/// Distinguish a measured empty array from absent or blank evidence.
pub(super) fn read_findings_evidence(
    path: &Path,
) -> homeboy_core::error::Result<Option<Vec<HomeboyFinding>>> {
    if !path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(path).map_err(|e| {
        homeboy_core::Error::internal_io(
            format!(
                "Failed to read lint findings file {}: {}",
                path.display(),
                e
            ),
            Some("lint.baseline.parse".to_string()),
        )
    })?;

    if content.trim().is_empty() {
        return Ok(None);
    }

    let mut payload: serde_json::Value = serde_json::from_str(&content).map_err(|e| {
        homeboy_core::Error::internal_io(
            format!("Malformed lint findings JSON in {}: {}", path.display(), e),
            Some("lint.baseline.parse".to_string()),
        )
    })?;

    structured_sidecar::validate_payload("lint.findings", &payload)?;

    let serde_json::Value::Array(ref mut raw_findings) = payload else {
        unreachable!("structured sidecar validation guarantees lint findings are an array");
    };

    for finding in raw_findings {
        normalize_flat_lint_finding(finding);
    }

    let findings: Vec<HomeboyFinding> = serde_json::from_value(payload).map_err(|e| {
        homeboy_core::Error::internal_io(
            format!("Malformed lint findings JSON in {}: {}", path.display(), e),
            Some("lint.baseline.parse".to_string()),
        )
    })?;

    Ok(Some(
        findings
            .into_iter()
            .map(|finding| normalize_sidecar_finding(finding, path))
            .collect(),
    ))
}

pub fn save_baseline_for_scope(
    source_path: &Path,
    component_id: &str,
    findings: &[HomeboyFinding],
    provenance: &LintBaselineProvenance,
) -> homeboy_core::error::Result<std::path::PathBuf> {
    let config = config(source_path, provenance);
    let metadata = LintBaselineMetadata {
        findings_count: findings.len(),
    };
    let fingerprints = findings.iter().map(|f| LintFingerprint(f).fingerprint());
    generic::save(&config, component_id, fingerprints, metadata)
}

pub fn load_baseline_for_scope(
    source_path: &Path,
    provenance: &LintBaselineProvenance,
) -> Option<LintBaseline> {
    let config = config(source_path, provenance);
    generic::load::<LintBaselineMetadata>(&config).unwrap_or_default()
}

pub fn compare(findings: &[HomeboyFinding], baseline: &LintBaseline) -> BaselineComparison {
    let items: Vec<LintFingerprint> = findings.iter().map(LintFingerprint).collect();
    generic::compare(&items, baseline)
}

/// Fingerprints of every lint baseline stored in the component's `homeboy.json`,
/// independent of the changed-file scope, tool set, or filters they were saved
/// under.
///
/// Persisted baseline keys (`lint:<digest>`) incorporate the run's scope, so a
/// scoped run (a release gate's `--changed-since <tag>`) can never *address* the
/// stored full-scope baseline by key. Fingerprints, however, identify individual
/// findings and are scope-independent: a finding present in any stored baseline
/// is pre-existing debt no matter which files the current run happened to scope.
pub fn stored_known_fingerprints(source_path: &Path) -> HashSet<String> {
    let json_path = BaselineConfig::new(source_path, BASELINE_KEY).json_path();
    let Ok(content) = std::fs::read_to_string(&json_path) else {
        return HashSet::new();
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&content) else {
        return HashSet::new();
    };
    let Some(baselines) = root.get("baselines").and_then(|value| value.as_object()) else {
        return HashSet::new();
    };
    baselines
        .iter()
        .filter(|(key, _)| key.starts_with(&format!("{BASELINE_KEY}:")))
        .filter_map(|(_, baseline)| baseline.get("known_fingerprints")?.as_array())
        .flatten()
        .filter_map(|fingerprint| fingerprint.as_str().map(str::to_string))
        .collect()
}

/// Reclassify findings already recorded in a stored baseline as known.
///
/// `comparison` was computed against a scope-specific reference (for example
/// findings measured at a git base). Any "new" item whose fingerprint is in
/// `stored` is pre-existing debt and is removed from `new_items`.
pub fn exclude_stored_known(
    mut comparison: BaselineComparison,
    stored: &HashSet<String>,
) -> BaselineComparison {
    if stored.is_empty() {
        return comparison;
    }
    let before = comparison.new_items.len();
    comparison
        .new_items
        .retain(|item| !stored.contains(&item.fingerprint));
    let removed = (before - comparison.new_items.len()) as i64;
    comparison.delta -= removed;
    comparison.drift_increased = !comparison.new_items.is_empty();
    comparison
}

/// Compare candidate findings with findings measured from an immutable source revision.
pub fn compare_against_findings(
    findings: &[HomeboyFinding],
    baseline_findings: &[HomeboyFinding],
) -> BaselineComparison {
    let baseline = LintBaseline {
        created_at: String::new(),
        context_id: "git-base".to_string(),
        item_count: baseline_findings.len(),
        known_fingerprints: baseline_findings
            .iter()
            .map(|finding| LintFingerprint(finding).fingerprint())
            .collect(),
        metadata: LintBaselineMetadata {
            findings_count: baseline_findings.len(),
        },
    };
    compare(findings, &baseline)
}

fn normalize_sidecar_finding(mut finding: HomeboyFinding, path: &Path) -> HomeboyFinding {
    if finding.source.is_none() {
        finding.source = Some(
            FindingSource::new("sidecar")
                .label("lint-findings")
                .path(path.display().to_string()),
        );
    }
    finding
        .metadata
        .entry("source_sidecar".to_string())
        .or_insert_with(|| serde_json::json!("lint-findings"));
    finding
        .metadata
        .entry("source_sidecar_path".to_string())
        .or_insert_with(|| serde_json::json!(path.display().to_string()));
    finding
}

/// Lift the flat `{source: "<tool>", code: "<rule>"}` shape the rust, go and
/// swift lint runners emit onto the canonical `source.kind`/`tool`/`rule` fields.
fn normalize_flat_lint_finding(finding: &mut serde_json::Value) {
    let Some(object) = finding.as_object_mut() else {
        return;
    };
    let source_kind = object
        .get("source")
        .and_then(|source| source.as_str())
        .map(str::to_string);
    if let Some(kind) = &source_kind {
        object.insert("source".to_string(), serde_json::json!({ "kind": kind }));
    }
    if !object.contains_key("tool") {
        let tool = source_kind
            .or_else(|| {
                object
                    .get("code")
                    .and_then(|code| code.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "lint".to_string());
        object.insert("tool".to_string(), serde_json::json!(tool));
    }
    if !object.contains_key("rule") {
        if let Some(code) = object
            .get("code")
            .and_then(|code| code.as_str())
            .map(str::to_string)
        {
            object.insert("rule".to_string(), serde_json::json!(code));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_scope() -> LintBaselineProvenance {
        LintBaselineProvenance::new(
            Vec::new(),
            vec!["lint".into()],
            "full",
            None,
            false,
            None,
            None,
        )
    }

    fn lint_finding(id: &str, category: &str, message: &str) -> HomeboyFinding {
        HomeboyFinding::builder("lint", message)
            .category(category)
            .rule(category)
            .fingerprint(id)
            .build()
    }

    #[test]
    fn fingerprint_and_context_label_fall_back_to_message_and_tool() {
        let finding = lint_finding("id-1", "security", "message");
        let fp = LintFingerprint(&finding);
        assert_eq!(fp.fingerprint(), "id-1");
        assert_eq!(fp.context_label(), "lint:security");

        let bare = HomeboyFinding::builder("phpcs", "bare message").build();
        let fp = LintFingerprint(&bare);
        assert_eq!(fp.fingerprint(), "bare message");
        assert_eq!(fp.context_label(), "lint:phpcs");
    }

    #[test]
    fn different_populations_do_not_share_a_baseline() {
        let dir = tempfile::tempdir().expect("temp dir");
        save_baseline_for_scope(
            dir.path(),
            "full",
            &[lint_finding("full", "lint", "full")],
            &full_scope(),
        )
        .expect("save full-scope baseline");
        // The same population finds its baseline under a scoped key, never the
        // legacy unscoped `lint` key.
        assert_ne!(full_scope().baseline_key, BASELINE_KEY);
        assert_eq!(
            load_baseline_for_scope(dir.path(), &full_scope())
                .expect("same population loads")
                .context_id,
            "full"
        );
        let cases = [
            (
                vec!["changed.rs".to_string()],
                "changed",
                None,
                false,
                None,
                None,
            ),
            (
                vec!["src/lib.rs".to_string()],
                "file",
                None,
                false,
                None,
                None,
            ),
            (
                vec!["src/**/*.rs".to_string()],
                "glob",
                None,
                false,
                None,
                None,
            ),
            (
                Vec::new(),
                "full",
                Some("style".to_string()),
                false,
                None,
                None,
            ),
            (Vec::new(), "full", None, true, None, None),
            (
                Vec::new(),
                "full",
                None,
                false,
                Some("Rule.One".to_string()),
                None,
            ),
            (
                Vec::new(),
                "full",
                None,
                false,
                None,
                Some("Rule.Two".to_string()),
            ),
        ];

        for (files, scope, category, errors_only, sniffs, exclude_sniffs) in cases {
            let provenance = LintBaselineProvenance::new(
                files,
                vec!["eslint".to_string()],
                scope,
                category,
                errors_only,
                sniffs,
                exclude_sniffs,
            );
            assert!(load_baseline_for_scope(dir.path(), &provenance).is_none());
        }
    }

    #[test]
    fn scoped_run_with_only_preexisting_findings_has_no_baseline_new() {
        let dir = tempfile::tempdir().expect("temp dir");
        // Stored baseline saved by a full-scope run.
        let full = LintBaselineProvenance::new(
            Vec::new(),
            vec!["phpcs".to_string()],
            "full",
            None,
            false,
            None,
            None,
        );
        let stored = vec![
            lint_finding("a", "style", "a"),
            lint_finding("b", "style", "b"),
            lint_finding("c", "style", "c"),
        ];
        save_baseline_for_scope(dir.path(), "full", &stored, &full).expect("save baseline");

        // A release gate runs scoped to the changed files: its key differs.
        let scoped = LintBaselineProvenance::new(
            vec!["src/one.php".to_string()],
            vec!["phpcs".to_string()],
            "changed",
            None,
            false,
            None,
            None,
        );
        assert_ne!(scoped.baseline_key, full.baseline_key);
        assert!(load_baseline_for_scope(dir.path(), &scoped).is_none());

        // Git-base measurement found nothing, so everything looks new.
        let current = vec![
            lint_finding("a", "style", "a"),
            lint_finding("b", "style", "b"),
        ];
        let comparison = compare_against_findings(&current, &[]);
        assert_eq!(comparison.new_items.len(), 2);

        let comparison = exclude_stored_known(comparison, &stored_known_fingerprints(dir.path()));

        assert!(comparison.new_items.is_empty());
        assert!(!comparison.drift_increased);
        assert_eq!(comparison.delta, 0);
    }

    #[test]
    fn stored_baseline_does_not_hide_genuinely_new_findings() {
        let dir = tempfile::tempdir().expect("temp dir");
        save_baseline_for_scope(
            dir.path(),
            "full",
            &[lint_finding("a", "style", "a")],
            &full_scope(),
        )
        .expect("save baseline");

        let current = vec![
            lint_finding("a", "style", "a"),
            lint_finding("z", "style", "z"),
        ];
        let comparison = exclude_stored_known(
            compare_against_findings(&current, &[]),
            &stored_known_fingerprints(dir.path()),
        );

        assert_eq!(comparison.new_items.len(), 1);
        assert_eq!(comparison.new_items[0].fingerprint, "z");
        assert!(comparison.drift_increased);
    }

    #[test]
    fn stored_known_fingerprints_ignores_non_lint_baselines() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("homeboy.json"),
            r#"{"baselines":{"audit":{"known_fingerprints":["audit-1"]},"lint":{"known_fingerprints":["unscoped-1"]},"lint:abc":{"known_fingerprints":["lint-1"]}}}"#,
        )
        .expect("write homeboy.json");

        let stored = stored_known_fingerprints(dir.path());

        assert_eq!(stored, HashSet::from(["lint-1".to_string()]));
        assert!(stored_known_fingerprints(&dir.path().join("missing")).is_empty());
    }
}
