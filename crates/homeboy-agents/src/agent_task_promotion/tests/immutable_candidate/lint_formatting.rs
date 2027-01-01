use super::*;
use crate::agent_task_gate::{
    AgentTaskGateInputSource, AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
};
use sha2::{Digest, Sha256};

fn with_lint_fixture(
    mode: &str,
    injected: bool,
    check: impl FnOnce(&Path, AgentTaskCandidate, AgentTaskPromotionReport, Vec<String>),
) {
    fixture(|repo, candidate, store| {
        let bin = tempfile::tempdir().unwrap();
        let trace = bin.path().join("trace");
        homeboy_test_support::write_executable(
            bin.path().join("homeboy"),
            r#"#!/bin/sh
set -eu
[ "$1 $2 $3 $4 $5 $6 $7 $8 $9" = "--placement local review lint fixture --path . --changed-since $HOMEBOY_LINT_BASE" ]
[ "$HOMEBOY_LINT_BASE" = "$FIXTURE_BASE" ]
if [ "${10-}" = --fix ]; then
  [ "$(git rev-parse HEAD)" = "$HOMEBOY_GATE_DIFF_HEAD" ]
  [ "${11-}" = --recorded-findings ]
  python3 - "${12-}" <<'PY'
import json, sys
findings = json.loads(sys.argv[1])
assert len(findings) == 1
finding = findings[0]
assert finding['file'] == 'dirty' and finding['fixable']
# Model the extension's recorded fixer registrations.
if finding['tool'] != 'rustfmt':
    sys.exit(1)
assert finding['rule'] == 'formatting'
PY
  echo fix >> "$TRACE"
  [ "$MODE" != noop ] || exit 0
  printf 'formatted\n' > dirty
  [ "$MODE" != failed ] || exit 1
  exit 0
fi
printf 'lint:%s\n' "$(command cat dirty)" >> "$TRACE"
if [ "$MODE" = unreadable ]; then exit 1; fi
if [ "$MODE" = no_verdict ]; then
  printf 'fixture-lint-tool: not found\n' >&2
  exit 127
fi
new='[{"fingerprint":"fmt"}]'
[ "$MODE" != mixed ] || new='[{"fingerprint":"fmt"},{"fingerprint":"old"}]'
tool=rustfmt
[ "$MODE" != clippy ] || tool=clippy
old_file=provider
[ "$MODE" != baseline ] || old_file=dirty
passed=false
code=1
format_finding='{"tool":"'"$tool"'","rule":"formatting","file":"dirty","message":"format dirty","fixable":true,"fingerprint":"fmt"},'
if grep -qx formatted dirty && [ "$MODE" != still_red ]; then
  [ "$MODE" = baseline ] || exit 0
  format_finding=''
  new='[]'
  passed=true
  code=0
fi
printf 'Checking formatting...\n'
printf '{"schema":"homeboy/command-result/v3","command":"review","operation":"lint","data":{"passed":%s,"exit_code":%s,"component":"fixture","baseline_comparison":{"new_items":%s},"findings":[%s{"tool":"clippy","file":"%s","message":"nonfixable finding","fixable":false,"fingerprint":"old"}]}}\n' "$passed" "$code" "$new" "$format_finding" "$old_file"
printf 'homeboy-gate-verdict final\n' >&2
exit "$code"
"#,
            0o755,
        ).unwrap();
        let mut options = request(repo, Some(candidate.clone()));
        let lint = "HOMEBOY_LINT_BASE=__HOMEBOY_COOK_BASE_SHA__ homeboy --placement local review lint fixture --path . --changed-since __HOMEBOY_COOK_BASE_SHA__".to_string();
        options.gates.verify = vec![
            lint.clone(),
            "printf 'first:%s\\n' \"$(command cat dirty)\" >> \"$TRACE\"; if [ \"$MODE\" = two_failures ]; then echo 'fixture test failed' >&2; exit 1; fi".into(),
            "printf 'last:%s\\n' \"$(command cat dirty)\" >> \"$TRACE\"".into(),
        ];
        if injected {
            options.gates.input_sources.push(AgentTaskGateInputSource {
                visibility: AgentTaskGateVisibility::Visible,
                source_kind: "homeboy-injected".into(),
                path: None,
                sha256: format!("sha256:{:x}", Sha256::digest(lint.as_bytes())),
                size_bytes: lint.len() as u64,
                redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
                label: Some("changed-component lint (fixture)".into()),
            });
        }
        options.gates.hydrate_dependencies = false;
        options.gates.gate_environment.variables.extend([
            (
                "PATH".into(),
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            ),
            ("MODE".into(), mode.into()),
            ("TRACE".into(), trace.display().to_string()),
            ("FIXTURE_BASE".into(), candidate.base_sha.clone()),
        ]);
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            run_verify_command: true,
            ..Default::default()
        };
        let mut checkpoints = Vec::new();
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |report| {
                checkpoints.push(report.candidate.clone());
                Ok(())
            },
            store,
        )
        .unwrap();
        assert_eq!(checkpoints, vec![Some(candidate.clone())]);
        let trace = std::fs::read_to_string(trace).unwrap();
        check(
            repo,
            candidate,
            report,
            trace.lines().map(str::to_owned).collect(),
        );
    });
}

#[test]
fn a_failed_lint_gate_does_not_skip_the_tests() {
    use crate::agent_task_cook_loop::{evaluate_cook_loop, AgentTaskCookLoopOptions};
    use crate::agent_task_gate::AgentTaskGateStatus;

    with_lint_fixture("two_failures", false, |repo, _, report, trace| {
        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        assert!(!report.finalization_eligible());
        assert_eq!(
            report.deterministic_gates[0].status,
            AgentTaskGateStatus::Failed
        );
        assert_eq!(
            report.deterministic_gates[1].status,
            AgentTaskGateStatus::Failed
        );
        assert_eq!(
            report.deterministic_gates[2].status,
            AgentTaskGateStatus::Skipped
        );
        assert!(trace.iter().any(|line| line == "first:uncommitted"));
        let feedback = evaluate_cook_loop(AgentTaskCookLoopOptions {
            source_request: serde_json::from_value(json!({
                "task_id": "lint-and-test", "executor": {"backend": "test"},
                "instructions": "change the candidate", "workspace": {"root": repo},
            }))
            .unwrap(),
            promotion_report: report,
            attempt: 1,
            max_attempts: 2,
            source_run_id: None,
            current_diff: String::new(),
            review_form: None,
            metadata: Value::Null,
            previous_failure_set: None,
        });
        let request = feedback.follow_up_request.expect("repair request");
        let failures = request.inputs["cook_loop"]["failed_gates"]
            .as_array()
            .unwrap();
        assert_eq!(
            failures
                .iter()
                .map(|failure| failure["gate_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["gate-1", "gate-2"]
        );
        assert!(request.instructions.contains("format dirty"));
        assert!(request.instructions.contains("fixture test failed"));
    });
}

#[test]
fn a_lint_gate_without_a_verdict_skips_the_tests() {
    use crate::agent_task_gate::AgentTaskGateStatus;

    with_lint_fixture("no_verdict", true, |_, _, report, trace| {
        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
        );
        assert!(report.deterministic_gates[0].environment_unavailable());
        for gate in &report.deterministic_gates[1..] {
            assert_eq!(gate.status, AgentTaskGateStatus::Skipped);
            assert_eq!(
                gate.skip_reason.as_ref().unwrap().blocking_gate_id,
                "gate-1"
            );
        }
        assert!(trace.iter().all(|line| line == "lint:uncommitted"));
    });
}

#[test]
fn formatting_only_lint_failure_is_fixed_without_an_agent_attempt() {
    with_lint_fixture("fix", true, |repo, original, report, trace| {
        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Applied,
            "{trace:?}"
        );
        let candidate = report.candidate.unwrap();
        assert_eq!(
            git_head(repo, &format!("{}^", candidate.candidate_sha)),
            original.candidate_sha
        );
        assert_eq!(
            homeboy_core::git::run_git_trimmed(repo, &["show", ":dirty"]).unwrap(),
            "formatted"
        );
        assert_eq!(report.provenance["lint_formatting_files"], json!(["dirty"]));
        assert_eq!(trace.iter().filter(|line| *line == "fix").count(), 1);
    });
}

#[test]
fn mixed_lint_findings_still_go_to_the_agent() {
    for (mode, injected) in [("mixed", true), ("unreadable", true), ("fix", false)] {
        with_lint_fixture(mode, injected, |_, original, report, trace| {
            assert_eq!(
                report.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
            );
            assert_eq!(report.candidate, Some(original));
            assert!(report.deterministic_gates[0].failure_evidence.is_some());
            assert!(!trace.iter().any(|line| line == "fix"));
        });
    }
}

#[test]
fn accepted_baseline_findings_do_not_block_the_formatting_fix() {
    with_lint_fixture("baseline", true, |_, _, report, trace| {
        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Applied,
            "{trace:?}"
        );
        assert_eq!(report.provenance["lint_formatting_files"], json!(["dirty"]));
        assert!(report.deterministic_gates[0]
            .stdout
            .contains("nonfixable finding"));
    });
}

#[test]
fn clippy_findings_go_to_the_agent() {
    with_lint_fixture("clippy", true, |_, original, report, trace| {
        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        assert_eq!(report.candidate, Some(original));
        assert!(report.deterministic_gates[0].stdout.contains("clippy"));
        assert!(!trace.iter().any(|line| line == "fix"));
    });
}

#[test]
fn a_failed_lint_fixer_keeps_the_original_candidate_and_findings() {
    for mode in ["failed", "noop", "still_red"] {
        with_lint_fixture(mode, true, |repo, original, report, trace| {
            assert_eq!(
                report.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
            );
            assert_eq!(report.candidate, Some(original.clone()));
            assert_eq!(git_head(repo, "HEAD"), original.base_sha);
            assert_eq!(
                homeboy_core::git::run_git_trimmed(repo, &["show", ":dirty"]).unwrap(),
                "uncommitted"
            );
            assert_eq!(
                std::fs::read_to_string(repo.join("dirty")).unwrap(),
                "uncommitted\n"
            );
            assert!(report.deterministic_gates[0]
                .stdout
                .contains("format dirty"));
            assert_eq!(
                report.deterministic_gates[0]
                    .candidate_checkout
                    .as_ref()
                    .unwrap()
                    .commit,
                original.candidate_sha
            );
            assert_eq!(
                trace.iter().filter(|line| *line == "fix").count(),
                1,
                "{trace:?}"
            );
        });
    }
}

#[test]
fn gates_after_a_formatting_fix_judge_the_fixed_tree() {
    with_lint_fixture("fix", true, |_, _, report, trace| {
        assert_eq!(
            trace,
            [
                "lint:uncommitted",
                "fix",
                "lint:formatted",
                "first:formatted",
                "last:formatted"
            ]
        );
        let candidate = report.candidate.unwrap();
        assert_eq!(report.deterministic_gates.len(), 3);
        for gate in report.deterministic_gates {
            assert_eq!(
                gate.status,
                crate::agent_task_gate::AgentTaskGateStatus::Succeeded
            );
            let checkout = gate.candidate_checkout.unwrap();
            assert_eq!(
                (checkout.commit, checkout.tree),
                (candidate.candidate_sha.clone(), candidate.tree_sha.clone())
            );
        }
    });
}
