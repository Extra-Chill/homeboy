#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORKFLOW="${ROOT}/.github/workflows/ci.yml"

assert_contains() {
  local needle="$1" label="$2"
  if ! grep -Fq -- "${needle}" "${WORKFLOW}"; then
    printf 'FAIL: %s\nmissing: %s\n' "${label}" "${needle}"
    exit 1
  fi
  printf 'PASS: %s\n' "${label}"
}

assert_contains 'cp -R "${RUNNER_TEMP}/homeboy-observations" differential-phase/candidate/homeboy-observations' 'candidate provenance retains observation evidence'
assert_contains 'HOMEBOY_CI_RESULTS_ARTIFACT: ${{ steps.reconcile.outputs.artifact-name }}' 'reconciled comment identifies the actual selected result artifact'
assert_contains 'CANDIDATE_STATUS: ${{ steps.reconcile.outputs.candidate-status }}' 'reconciliation reports the candidate timeout even if its final verdict differs'
assert_contains 'name: Report failed reconciliation' 'differential verdict has a failure reporter'
assert_contains 'name: Report failed sharded reconciliation' 'sharded verdict has a failure reporter'
assert_contains 'GITHUB_PR_URL: ${{ github.event.pull_request.html_url }}' 'reconciled comment receives a resolvable PR URL'
assert_contains 'HOMEBOY_TEST_TIMEOUT_SECONDS: ${{ inputs.test-timeout-seconds }}' 'reconciled comment receives the test timeout budget'
assert_contains 'HOMEBOY_ACTION_EXECUTION_TIMEOUT_SECONDS: ${{ inputs.execution-timeout-seconds }}' 'reconciled comment receives the execution timeout budget'
assert_contains 'GITHUB_RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}' 'reconciled comment links the current workflow run'

python3 - "${WORKFLOW}" <<'PY'
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import yaml

steps = yaml.safe_load(Path(sys.argv[1]).read_text())["jobs"]["candidate"]["steps"]
names = [step.get("name") for step in steps]
check = names.index("Fail candidate phase when terminal evidence is not pass")
assert names.index("Upload candidate phase evidence") < check
with tempfile.TemporaryDirectory() as workspace:
    root = Path(workspace)
    (root / ".homeboy-action").symlink_to(Path(sys.argv[1]).resolve().parents[2])
    retained = root / "differential-phase/candidate/homeboy-ci-results/review-test.json"
    retained.parent.mkdir(parents=True)
    cases = [
        ("timeout", 124, "success", "infrastructure", 1),
        ("fail", 2, "failure", "infrastructure", 1),
        ("fail", 1, "failure", "findings", 0),
    ]
    for result, code, outcome, category, expected in cases:
        payload = json.dumps({"exit_code": code, "data": {"failure": {"category": category}}})
        retained.write_text(payload)
        env = dict(os.environ, PHASE_OUTCOME=outcome, COMMAND="review test", DIFFERENTIAL_GATING="true",
                   RESULTS=json.dumps({"review test": result}))
        process = subprocess.run(["bash", "-e", "-c", steps[check]["run"]], cwd=root, env=env)
        assert process.returncode == expected, (result, code, process.returncode)
        assert retained.read_text() == payload
PY

printf 'Reusable workflow timeout triage contract checks passed.\n'
