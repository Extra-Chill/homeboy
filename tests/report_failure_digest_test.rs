use std::path::Path;

use homeboy::commands::runs::report::{render_failure_digest_from_args, FailureDigestArgs};

#[path = "support/mod.rs"]
mod support;

use support::write_file;

const LINT_JSON: &str = include_str!("fixtures/failure_digest/lint.json");
const TEST_JSON: &str = include_str!("fixtures/failure_digest/test.json");
const TOOLING_JSON: &str = include_str!("fixtures/failure_digest/tooling.json");

fn tmp_dir(name: &str) -> tempfile::TempDir {
    support::temp_dir(&format!("failure-digest-{name}"))
}

fn render(dir: &Path, results: &str, autofix_enabled: bool, autofix_attempted: bool) -> String {
    render_failure_digest_from_args(&FailureDigestArgs {
        output_dir: dir.to_string_lossy().to_string(),
        results: results.to_string(),
        run_url: Some("https://github.com/Extra-Chill/homeboy/actions/runs/123".to_string()),
        tooling_json: None,
        commands: Some("lint,test".to_string()),
        autofix_commands: None,
        autofix_enabled,
        autofix_attempted,
        format: "markdown".to_string(),
    })
    .expect("failure digest should render")
}

fn lint_json_with_findings(count: usize) -> String {
    let findings = (1..=count)
        .map(|idx| {
            format!(
                r#"{{"tool":"eslint","rule":"no-debugger","severity":"error","file":"src/file{idx}.js","line":{idx},"message":"Unexpected debugger statement"}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(
        r#"{{
            "success": false,
            "data": {{
                "passed": false,
                "summary": "{count} lint finding(s)",
                "findings": [{findings}]
            }}
        }}"#
    )
}

mod digest_rendering_tests {
    use super::*;

    #[test]
    fn renders_lint_failure_digest_from_fixture() {
        let guard = tmp_dir("lint");
        let dir = guard.path();
        write_file(dir, "lint.json", LINT_JSON);

        let markdown = render(dir, r#"{"lint":"fail"}"#, false, false);

        assert!(markdown.contains("## Failure Digest"));
        assert!(markdown.contains("### Lint Failure Digest"));
        assert!(!markdown.contains("### Test Failure Digest"));
    }

    #[test]
    fn caps_lint_findings_in_failure_digest() {
        let guard = tmp_dir("lint-cap");
        let dir = guard.path();
        write_file(dir, "lint.json", &lint_json_with_findings(12));

        let markdown = render(dir, r#"{"lint":"fail"}"#, false, false);

        assert!(markdown.contains("- Actionable lint findings (10 shown):"));
        assert!(markdown.contains(
            "10. `src/file10.js:10` [error] eslint/no-debugger: Unexpected debugger statement"
        ));
        assert!(markdown.contains(
            "- 2 more lint finding(s) omitted from this comment; see `lint.json` or the full lint log."
        ));
        assert!(!markdown.contains("src/file11.js"));
    }

    #[test]
    fn renders_test_failure_digest_from_fixture() {
        let guard = tmp_dir("test");
        let dir = guard.path();
        write_file(dir, "test.json", TEST_JSON);

        let markdown = render(dir, r#"{"test":"fail"}"#, false, false);

        assert!(markdown.contains("### Test Failure Digest"));
        assert!(markdown.contains("- Failed tests: **2**"));
    }

    #[test]
    fn classifies_failure_origin_against_baseline_artifact() {
        let distinct_baseline = r#"{
            "success": false,
            "data": {
                "findings": [
                    {
                        "tool": "test",
                        "message": "existing unrelated failure",
                        "file": "tests/other_test.rs",
                        "metadata": {"test_name": "test_existing_failure"}
                    }
                ]
            }
        }"#;
        for (name, baseline, expected) in [
            (
                "branch-introduced",
                distinct_baseline,
                vec!["- `test`: **branch-introduced** (head: 2, baseline: 1, shared: 0)"],
            ),
            (
                "baseline-present",
                TEST_JSON,
                vec!["- `test`: **baseline-present** (head: 2, baseline: 2, shared: 2)"],
            ),
            (
                "inconclusive",
                "not json",
                vec![
                    "- `test`: **inconclusive** (baseline artifact `",
                    "failed to parse",
                ],
            ),
        ] {
            let guard = tmp_dir(&format!("origin-{name}"));
            let dir = guard.path();
            write_file(dir, "test.json", TEST_JSON);
            write_file(dir, "baseline-test.json", baseline);

            let markdown = render(dir, r#"{"test":"fail"}"#, false, false);

            assert!(
                markdown.contains("### Failure origin classification"),
                "{name}"
            );
            for line in expected {
                assert!(
                    markdown.contains(line),
                    "{name}: missing `{line}`\n{markdown}"
                );
            }
        }
    }

    #[test]
    fn reports_baseline_red_with_command_and_artifact_evidence() {
        let guard = tmp_dir("origin-baseline-red");
        let dir = guard.path();
        write_file(dir, "lint.json", LINT_JSON);
        write_file(
            dir,
            "baseline-lint.json",
            r#"{
                "success": false,
                "error": {
                    "code": "process.failed",
                    "message": "FMT SUMMARY: 7 files need formatting",
                    "details": {
                        "baseline_command": "cargo fmt --check",
                        "stderr_path": "baseline/lint.stderr.log"
                    }
                },
                "data": {
                    "artifacts": [
                        {"label":"format summary","path":"baseline/fmt-summary.txt"}
                    ]
                }
            }"#,
        );

        let markdown = render(dir, r#"{"lint":"fail"}"#, false, false);

        assert!(markdown.contains("- `lint`: **baseline-red** (head: 3, baseline: 0, shared: 0)"));
        assert!(markdown.contains("  - Baseline command: `cargo fmt --check`"));
        assert!(markdown.contains("  - Baseline artifact: `"));
        assert!(markdown.contains("format summary `baseline/fmt-summary.txt`"));
        assert!(markdown.contains("stderr_path `baseline/lint.stderr.log`"));
    }

    #[test]
    fn autofix_attempt_decides_overall_classification() {
        for (name, results, attempted, expected) in [
            (
                "not-attempted",
                r#"{"lint":"fail","test":"fail"}"#,
                false,
                vec!["- Overall: **auto_fixable**", "  - `lint`", "  - `test`"],
            ),
            (
                "attempted",
                r#"{"lint":"fail"}"#,
                true,
                vec![
                    "- Overall: **human_needed**",
                    "- Autofix attempted this run: **yes**",
                    "  - `lint`",
                ],
            ),
        ] {
            let guard = tmp_dir(&format!("autofix-{name}"));
            let dir = guard.path();
            write_file(dir, "lint.json", LINT_JSON);
            write_file(dir, "test.json", TEST_JSON);

            let markdown = render(dir, results, true, attempted);

            for line in expected {
                assert!(
                    markdown.contains(line),
                    "{name}: missing `{line}`\n{markdown}"
                );
            }
        }
    }

    #[test]
    fn missing_json_renders_explicit_structured_details_unavailable() {
        let guard = tmp_dir("missing");
        let dir = guard.path();

        let markdown = render(dir, r#"{"lint":"fail","test":"fail"}"#, false, false);

        assert!(markdown.contains("- No structured lint details available."));
        assert!(markdown.contains("- No structured test failure details available."));
    }

    #[test]
    fn error_statuses_render_command_sections_and_classify_as_failures() {
        let guard = tmp_dir("error-statuses");
        let dir = guard.path();

        let markdown = render(dir, r#"{"lint":"error","test":"error"}"#, false, false);

        assert!(markdown.contains("### Lint Failure Digest"));
        assert!(markdown.contains("### Test Failure Digest"));
        assert!(markdown.contains("- Overall: **human_needed**"));
        assert!(markdown.contains("  - `lint`"));
        assert!(markdown.contains("  - `test`"));
    }

    #[test]
    fn renders_tooling_metadata_from_json_file() {
        let guard = tmp_dir("tooling");
        let dir = guard.path();
        let tooling_path = dir.join("tooling.json");
        write_file(dir, "tooling.json", TOOLING_JSON);

        let markdown = render_failure_digest_from_args(&FailureDigestArgs {
            output_dir: dir.to_string_lossy().to_string(),
            results: r#"{"lint":"pass"}"#.to_string(),
            run_url: None,
            tooling_json: Some(tooling_path.to_string_lossy().to_string()),
            commands: Some("lint".to_string()),
            autofix_commands: None,
            autofix_enabled: false,
            autofix_attempted: false,
            format: "markdown".to_string(),
        })
        .expect("failure digest should render");

        assert!(markdown.contains("### Tooling metadata"));
        assert!(markdown.contains("- action_repository: `Extra-Chill/homeboy-action`"));
        assert!(markdown.contains("- extension_id: `wordpress`"));
    }
}
