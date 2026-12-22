//! Lint command output builders — owns the unified lint output envelope.
//!
//! Mirrors `core/extension/test/report.rs` — the command layer calls a single
//! builder function to convert a workflow result into the command output tuple.

use homeboy_core::ci_profile::CiContext;
use homeboy_core::finding::FindingProducerSummary;
use homeboy_core::finding::HomeboyFinding;
use homeboy_extension_contract::AppliedLintFix;
pub use homeboy_extension_contract::LintCommandOutput;
use homeboy_extension_contract::{
    phase_failure_category_from_exit_code, phase_status_from_exit_code, PhaseFailure,
    PhaseFailureCategory, PhaseReport, VerificationPhase, PHASE_INFRASTRUCTURE_EXIT_CODE,
};

use super::baseline::{finding_fingerprint, BaselineComparison};
use super::fix::LintFixRun;

use super::run::{producer_unavailable, FormattingFindings, LintRunWorkflowResult};

/// Build output from a main lint workflow result.
pub fn from_main_workflow(result: LintRunWorkflowResult) -> (LintCommandOutput, i32) {
    from_main_workflow_with_ci_context(result, None)
}

pub fn from_main_workflow_with_ci_context(
    result: LintRunWorkflowResult,
    ci_context: Option<CiContext>,
) -> (LintCommandOutput, i32) {
    let (exit_code, phase, failure) = lint_verdict(&result);
    let json_summary = result.summary.is_some();

    (
        LintCommandOutput {
            passed: exit_code == 0,
            status: result.status,
            component: result.component,
            exit_code,
            phase,
            failure,
            autofix: result.autofix,
            hints: result.hints,
            baseline_comparison: result.baseline_comparison,
            baseline_provenance: result.baseline_provenance.map(|provenance| {
                serde_json::to_value(provenance).expect("lint provenance serializes")
            }),
            formatting_findings: result.formatting_findings,
            findings: if json_summary { None } else { result.findings },
            producer_summaries: result.producer_summaries,
            summary: result.summary,
            self_check_capture: result.self_check_capture,
            cargo_target: result.cargo_target,
            ci_context,
            extension_phase_timings: result.extension_phase_timings,
            actionable: None,
        },
        exit_code,
    )
}

/// Structured failure evidence for a lint run record: the phase failure, a
/// bounded digest of the findings, and each producer that failed to run with
/// its reason. `None` when the run passed.
pub fn lint_failure_evidence(result: &LintRunWorkflowResult) -> Option<serde_json::Value> {
    const DIGEST_LIMIT: usize = 5;
    let (_, _, failure) = lint_verdict(result);
    let failure = failure?;
    let findings = result.findings.as_deref().unwrap_or_default();
    let digest = findings
        .iter()
        .take(DIGEST_LIMIT)
        .map(|finding| {
            serde_json::json!({
                "tool": finding.tool,
                "location": finding_location(finding),
                "rule": finding.rule,
                "message": finding.message,
            })
        })
        .collect::<Vec<_>>();
    let unavailable = result
        .producer_summaries
        .iter()
        .filter(|producer| producer_unavailable(producer))
        .map(|producer| {
            serde_json::json!({
                "tool": producer.tool,
                "status": producer.status,
                "reason": producer_reason(producer),
            })
        })
        .collect::<Vec<_>>();
    Some(serde_json::json!({
        "phase": failure.phase,
        "category": failure.category,
        "summary": failure.summary,
        "finding_count": findings.len(),
        "findings": digest,
        "unavailable_producers": unavailable,
    }))
}

/// The single lint verdict: process exit code, phase report, and failure.
fn lint_verdict(result: &LintRunWorkflowResult) -> (i32, PhaseReport, Option<PhaseFailure>) {
    // Exit code should reflect the computed status, not just the extension's
    // shell exit code. When findings exist but the extension exited 0, the
    // process must still exit non-zero so CI treats it as a failure (#696).
    // An infrastructure failure exits with the documented infrastructure code
    // even when the runner itself exited 1, so callers never read it as a
    // findings verdict on the code under review.
    let exit_code = if result.infrastructure_failure || result.exit_code >= 2 {
        PHASE_INFRASTRUCTURE_EXIT_CODE
    } else if result.status == "failed" && result.exit_code == 0 {
        1
    } else {
        result.exit_code
    };
    let findings = result.findings.as_deref().unwrap_or_default();
    let finding_count = findings.len();
    let drift_summary =
        if exit_code == 1 && !result.infrastructure_failure && result.formatting_findings.is_none()
        {
            result
                .baseline_comparison
                .as_ref()
                .and_then(|comparison| baseline_drift_summary(comparison, findings))
        } else {
            None
        };
    if let Some(base) = result.invalid_base() {
        let summary = format!(
            "{finding_count} lint finding(s) could not be compared with the base: {}",
            base.summary()
        );
        return (
            exit_code,
            PhaseReport {
                phase: VerificationPhase::Lint,
                status: homeboy_extension_contract::PhaseStatus::Error,
                exit_code: Some(exit_code),
                summary,
            },
            Some(PhaseFailure {
                phase: VerificationPhase::Lint,
                category: PhaseFailureCategory::BaselineInvalid,
                summary: format!(
                    "{finding_count} lint finding(s) could not be compared with the base: {}",
                    base.message()
                ),
            }),
        );
    }
    let context = failure_context(
        exit_code,
        findings,
        result.baseline_comparison.as_ref(),
        &result.producer_summaries,
        drift_summary.is_some(),
    );
    let phase = lint_phase_report(
        exit_code,
        &result.status,
        finding_count,
        &result.producer_summaries,
        result.infrastructure_failure,
        drift_summary.as_deref(),
        &context,
    );
    let failure = (exit_code != 0).then(|| {
        lint_phase_failure(
            exit_code,
            finding_count,
            result.formatting_findings.as_ref(),
            result.infrastructure_failure,
            drift_summary.as_deref(),
            &context,
        )
    });
    (exit_code, phase, failure)
}

/// Suffix naming what a failed run found and what it could not measure: the
/// first finding location, the split between new findings and findings
/// already on the base, and each producer that failed to run with its reason.
fn failure_context(
    exit_code: i32,
    findings: &[HomeboyFinding],
    comparison: Option<&BaselineComparison>,
    producer_summaries: &[FindingProducerSummary],
    drift_summarized: bool,
) -> String {
    if exit_code == 0 {
        return String::new();
    }
    // A drift summary already names the new findings and their location.
    let mut details = Vec::new();
    if let Some(location) = findings
        .iter()
        .find_map(finding_location)
        .filter(|_| !drift_summarized)
    {
        details.push(format!("first: {location}"));
    }
    if let Some(comparison) = comparison.filter(|_| !findings.is_empty() && !drift_summarized) {
        let new = comparison.new_items.len().min(findings.len());
        details.push(format!(
            "{new} new, {} already on base",
            findings.len() - new
        ));
    }
    let mut context = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join("; "))
    };
    for producer in producer_summaries
        .iter()
        .filter(|producer| producer_unavailable(producer))
    {
        context.push_str(&format!("; {} unavailable", producer.tool));
        if let Some(reason) = producer_reason(producer) {
            context.push_str(&format!(": {reason}"));
        }
    }
    context
}

fn finding_location(finding: &HomeboyFinding) -> Option<String> {
    let file = finding.location.file.as_deref()?;
    Some(match finding.location.line.filter(|&line| line > 0) {
        Some(line) => format!("{file}:{line}"),
        None => file.to_owned(),
    })
}

fn producer_reason(producer: &FindingProducerSummary) -> Option<&str> {
    producer
        .metadata
        .get("reason")
        .and_then(serde_json::Value::as_str)
}

fn baseline_drift_summary(
    comparison: &BaselineComparison,
    findings: &[HomeboyFinding],
) -> Option<String> {
    let first = comparison
        .new_items
        .first()
        .filter(|_| comparison.drift_increased)?;
    let matching_finding = findings
        .iter()
        .find(|finding| finding_fingerprint(finding) == first.fingerprint);
    let count = comparison.new_items.len();
    let mut summary = if count == 1 {
        let tool = matching_finding.map_or_else(
            || first.context_label.strip_prefix("lint:").unwrap_or("lint"),
            |finding| finding.tool.as_str(),
        );
        format!("baseline drift: 1 new {tool} finding")
    } else {
        format!("baseline drift: {count} new lint findings")
    };
    if let Some(location) = matching_finding.and_then(finding_location) {
        let label = if count == 1 { "" } else { "e.g. " };
        summary.push_str(&format!(" ({label}{location})"));
    }
    Some(summary)
}

fn lint_phase_report(
    exit_code: i32,
    status: &str,
    finding_count: usize,
    producer_summaries: &[FindingProducerSummary],
    infrastructure_failure: bool,
    drift_summary: Option<&str>,
    context: &str,
) -> PhaseReport {
    PhaseReport {
        phase: VerificationPhase::Lint,
        status: if infrastructure_failure {
            homeboy_extension_contract::PhaseStatus::Error
        } else {
            phase_status_from_exit_code(exit_code)
        },
        exit_code: Some(exit_code),
        summary: if exit_code == 0 && finding_count == 0 {
            "lint phase passed with no findings".to_string()
        } else if exit_code == 0 {
            // A passing exit code with retained findings is the advisory/warning-only
            // case. The phase really did pass, but claiming "no findings" contradicts
            // the structured `findings` and `producer_summaries` in the same envelope.
            if producer_summaries.is_empty() {
                format!(
                    "lint phase passed with {} advisory finding(s)",
                    finding_count
                )
            } else {
                format!(
                    "lint phase passed with {} advisory finding(s) across {}",
                    finding_count,
                    producer_summary_label(producer_summaries)
                )
            }
        } else if infrastructure_failure || exit_code >= 2 {
            format!("lint phase infrastructure failure (exit {exit_code}){context}")
        } else if let Some(summary) = drift_summary {
            format!("{summary}{context}")
        } else if !producer_summaries.is_empty() {
            format!(
                "lint phase failed with {} finding(s) across {}{context}",
                finding_count,
                producer_summary_label(producer_summaries)
            )
        } else if finding_count > 0 {
            format!("lint phase reported {finding_count} finding(s){context}")
        } else {
            format!("lint phase {status} (exit {exit_code}){context}")
        },
    }
}

fn producer_summary_label(producer_summaries: &[FindingProducerSummary]) -> String {
    producer_summaries
        .iter()
        .map(|producer| {
            format!(
                "{} {}: {}",
                producer.tool, producer.status, producer.finding_count
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build a [`LintCommandOutput`] from a `homeboy review lint --fix` dispatch.
///
/// The fix path receives a [`LintFixRun`] rather than the usual lint workflow
/// result. The applied autofix is surfaced via the `autofix` field on
/// `LintCommandOutput` so consumers see a consistent shape regardless of which
/// mode was requested.
///
/// Exit code semantics: autofixable findings should never fail the run, so
/// the fix dispatch returns exit 0 even when fixes were applied. Real fixer
/// errors propagate through `Result` and never reach this builder.
pub fn from_lint_fix(component_label: String, run: LintFixRun) -> (LintCommandOutput, i32) {
    let exit_code = 0;
    let phase = PhaseReport {
        phase: VerificationPhase::Lint,
        status: phase_status_from_exit_code(exit_code),
        exit_code: Some(exit_code),
        summary: if run.applied {
            format!(
                "lint phase auto-fix applied to {} file(s)",
                run.files_modified
            )
        } else if run.files_modified > 0 {
            "lint phase auto-fix dry run".to_string()
        } else {
            "lint phase auto-fix found no autofixable findings".to_string()
        },
    };

    let mut hints = run.hints.clone();
    if run.applied {
        hints.push(format!(
            "Re-run lint to confirm clean: homeboy review lint {}",
            component_label
        ));
    } else if run.files_modified == 0 && run.warnings.is_empty() {
        hints.push("No autofixable findings detected.".to_string());
    }
    let hints = if hints.is_empty() { None } else { Some(hints) };

    let autofix = AppliedLintFix {
        files_modified: run.files_modified,
        rerun_recommended: run.applied,
        changed_files: run.changed_files.clone(),
        fix_summary: run.fix_summary.clone(),
    };

    (
        LintCommandOutput {
            passed: true,
            status: "passed".to_string(),
            component: component_label,
            exit_code,
            phase,
            failure: None,
            autofix: Some(autofix),
            hints,
            baseline_comparison: None,
            baseline_provenance: None,
            formatting_findings: None,
            findings: None,
            producer_summaries: Vec::new(),
            summary: None,
            self_check_capture: None,
            cargo_target: None,
            ci_context: None,
            extension_phase_timings: Vec::new(),
            actionable: None,
        },
        exit_code,
    )
}

fn lint_phase_failure(
    exit_code: i32,
    finding_count: usize,
    formatting_findings: Option<&FormattingFindings>,
    infrastructure_failure: bool,
    drift_summary: Option<&str>,
    context: &str,
) -> PhaseFailure {
    if let Some(formatting) = formatting_findings {
        let count = formatting.files.len();
        return PhaseFailure {
            phase: VerificationPhase::Format,
            category: PhaseFailureCategory::Findings,
            summary: format!(
                "format check found {} unformatted file(s): {}",
                count,
                formatting.files.join(", ")
            ),
        };
    }
    let category = if infrastructure_failure {
        PhaseFailureCategory::Infrastructure
    } else {
        phase_failure_category_from_exit_code(exit_code)
    };
    PhaseFailure {
        phase: VerificationPhase::Lint,
        summary: match category {
            PhaseFailureCategory::Infrastructure | PhaseFailureCategory::BaselineInvalid => {
                format!("lint runner infrastructure failure (exit {exit_code}){context}")
            }
            PhaseFailureCategory::Findings => {
                if let Some(summary) = drift_summary {
                    format!("{summary}{context}")
                } else if finding_count > 0 {
                    format!("{finding_count} lint finding(s) detected{context}")
                } else {
                    format!("lint phase reported findings (exit {exit_code}){context}")
                }
            }
        },
        category,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lint_phase_summary_aggregates_multiple_producers() {
        let result = LintRunWorkflowResult {
            status: "failed".to_string(),
            component: "fixture".to_string(),
            exit_code: 1,
            harness_error: false,
            infrastructure_failure: false,
            autofix: None,
            hints: None,
            baseline_comparison: None,
            baseline_provenance: None,
            formatting_findings: None,
            findings: Some(vec![
                HomeboyFinding::builder("eslint", "eslint error").build(),
                HomeboyFinding::builder("phpstan", "phpstan error").build(),
            ]),
            producer_summaries: vec![
                FindingProducerSummary::new("phpcs", "passed").finding_count(0),
                FindingProducerSummary::new("eslint", "failed").finding_count(1),
                FindingProducerSummary::new("phpstan", "failed").finding_count(1),
            ],
            summary: None,
            self_check_capture: None,
            extension_phase_timings: Vec::new(),
            cargo_target: Some(homeboy_core::CargoTargetEvidence {
                path: "/shared/cargo-target".to_string(),
                resolution: "shared".to_string(),
                owner: "component:fixture".to_string(),
            }),
        };

        let (output, exit_code) = from_main_workflow(result);

        assert_eq!(exit_code, 1);
        assert_eq!(
            serde_json::to_value(&output).expect("lint output serializes")["cargo_target"]["owner"],
            "component:fixture"
        );
        assert_eq!(
            output.phase.summary,
            "lint phase failed with 2 finding(s) across phpcs passed: 0, eslint failed: 1, phpstan failed: 1"
        );
    }

    #[test]
    fn lint_phase_names_baseline_drift_when_all_producers_pass() {
        let finding = HomeboyFinding::builder("eslint", "Unused eslint-disable directive")
            .file("src/editor/index.js")
            .line(5)
            .build();
        let comparison =
            super::super::baseline::compare_against_findings(std::slice::from_ref(&finding), &[]);
        let result = LintRunWorkflowResult {
            status: "failed".to_string(),
            component: "fixture".to_string(),
            exit_code: 1,
            harness_error: false,
            infrastructure_failure: false,
            autofix: None,
            hints: None,
            baseline_comparison: Some(comparison),
            baseline_provenance: None,
            formatting_findings: None,
            findings: Some(vec![finding]),
            producer_summaries: vec![
                FindingProducerSummary::new("eslint", "passed").finding_count(1)
            ],
            summary: None,
            self_check_capture: None,
            extension_phase_timings: Vec::new(),
            cargo_target: None,
        };

        let (output, exit_code) = from_main_workflow(result);

        assert_eq!(exit_code, 1);
        let expected = "baseline drift: 1 new eslint finding (src/editor/index.js:5)";
        assert_eq!(output.phase.summary, expected);
        let failure = output.failure.expect("drift failure");
        assert_eq!(failure.category, PhaseFailureCategory::Findings);
        assert_eq!(failure.summary, expected);
    }

    /// A passing lint only claims "no findings" when there were none; advisory
    /// findings are still reported.
    #[test]
    fn passing_lint_summary_distinguishes_advisory_findings_from_none() {
        for (findings, producer_count, expected) in [
            (
                vec![HomeboyFinding::builder("phpcs", "phpcs warning")
                    .severity("warning")
                    .build()],
                1,
                "lint phase passed with 1 advisory finding(s) across phpcs passed: 1",
            ),
            (Vec::new(), 0, "lint phase passed with no findings"),
        ] {
            let result = LintRunWorkflowResult {
                status: "passed".to_string(),
                component: "fixture".to_string(),
                exit_code: 0,
                harness_error: false,
                infrastructure_failure: false,
                autofix: None,
                hints: None,
                baseline_comparison: None,
                baseline_provenance: None,
                formatting_findings: None,
                findings: Some(findings),
                producer_summaries: vec![
                    FindingProducerSummary::new("phpcs", "passed").finding_count(producer_count)
                ],
                summary: None,
                self_check_capture: None,
                extension_phase_timings: Vec::new(),
                cargo_target: None,
            };

            let (output, exit_code) = from_main_workflow(result);

            assert_eq!(exit_code, 0);
            assert_eq!(
                output.phase.status,
                homeboy_extension_contract::PhaseStatus::Passed
            );
            assert_eq!(output.phase.summary, expected);
        }
    }

    #[test]
    fn formatting_findings_surface_as_format_failure() {
        let result = LintRunWorkflowResult {
            status: "failed".to_string(),
            component: "fixture".to_string(),
            exit_code: 1,
            harness_error: false,
            infrastructure_failure: false,
            autofix: None,
            hints: None,
            baseline_comparison: None,
            baseline_provenance: None,
            formatting_findings: Some(FormattingFindings {
                files: vec!["src/lib.rs".to_string(), "src/main.rs".to_string()],
            }),
            findings: Some(Vec::new()),
            producer_summaries: Vec::new(),
            summary: None,
            self_check_capture: None,
            extension_phase_timings: Vec::new(),
            cargo_target: None,
        };

        let (output, exit_code) = from_main_workflow(result);

        assert_eq!(exit_code, 1);
        let failure = output.failure.expect("format failure");
        assert_eq!(failure.phase, VerificationPhase::Format);
        assert_eq!(failure.category, PhaseFailureCategory::Findings);
        assert_eq!(
            failure.summary,
            "format check found 2 unformatted file(s): src/lib.rs, src/main.rs"
        );
    }

    #[test]
    fn infrastructure_producer_overrides_exit_one_finding_classification() {
        let result = LintRunWorkflowResult {
            status: "error".to_string(),
            component: "fixture".to_string(),
            exit_code: 1,
            harness_error: false,
            infrastructure_failure: true,
            autofix: None,
            hints: None,
            baseline_comparison: None,
            baseline_provenance: None,
            formatting_findings: None,
            findings: Some(Vec::new()),
            producer_summaries: vec![FindingProducerSummary::new(
                "homeboy-extension-runner",
                "error",
            )
            .finding_count(0)],
            summary: None,
            self_check_capture: None,
            extension_phase_timings: Vec::new(),
            cargo_target: None,
        };

        let (output, exit_code) = from_main_workflow(result);

        assert_eq!(exit_code, PHASE_INFRASTRUCTURE_EXIT_CODE);
        assert_eq!(output.status, "error");
        assert_eq!(
            output.phase.status,
            homeboy_extension_contract::PhaseStatus::Error
        );
        assert_eq!(
            output.phase.summary,
            "lint phase infrastructure failure (exit 2); homeboy-extension-runner unavailable"
        );
        let failure = output.failure.expect("infrastructure failure");
        assert_eq!(failure.category, PhaseFailureCategory::Infrastructure);
        assert_eq!(
            failure.summary,
            "lint runner infrastructure failure (exit 2); homeboy-extension-runner unavailable"
        );
    }
}
