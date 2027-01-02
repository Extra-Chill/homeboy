#!/usr/bin/env python3
"""Exercise the real planner and self-built Candidate Test handoff."""

import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile

import yaml


ROOT = Path(__file__).resolve().parents[2]
workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
inputs = workflow[True]['workflow_call']['inputs']
jobs = workflow['jobs']
plan = next(step for step in jobs['plan']['steps'] if step.get('id') == 'plan')
prepared = jobs['candidate']
self_built = jobs['candidate-test-build']
reconcile = jobs['reconcile']
policy = jobs['policy']


def run_script(script, cwd, **environment):
    return subprocess.run(
        ['bash', '-e', '-o', 'pipefail', '-c', script], cwd=cwd,
        env={**os.environ, **environment}, text=True, capture_output=True, timeout=15,
    )


def run_plan(error=None, **overrides):
    values = {name: entry.get('default', '') for name, entry in inputs.items()}
    values.update({'commands': 'review lint,review test --skip-lint,bench', **overrides})
    # Resolve the two component-mode conditionals in the plan step's env.
    component_values = {'COMMANDS': '', 'TEST_SHARDS': '1'}
    environment = {}
    for name, expression in plan['env'].items():
        input_name = expression.split('inputs.')[-1].split()[0]
        assert expression == f'${{{{ inputs.{input_name} }}}}' or expression.startswith(
            "${{ inputs.components == '' && inputs."
        ), expression
        environment[name] = (
            component_values[name] if values['components'] and name in component_values
            else values[input_name] or ('1' if name == 'TEST_SHARDS' else '')
        )
    with tempfile.TemporaryDirectory() as directory:
        output = Path(directory) / 'outputs'
        result = run_script(plan['run'], ROOT, **environment, GITHUB_OUTPUT=str(output))
        if error:
            assert result.returncode != 0 and not output.exists(), result
            assert f'test-build-command cannot be combined with {error}' in result.stdout, result
            return
        result.check_returncode()
        return dict(line.split('=', 1) for line in output.read_text().splitlines())


def rows(outputs, key):
    return json.loads(outputs[key])['include']


assert inputs['test-build-command']['type'] == inputs['test-build-binary-path']['type'] == 'string'
assert inputs['test-build-command']['default'] == ''
assert inputs['test-build-binary-path']['default'] == 'target/debug/homeboy'

# With defaults, the prepared job still runs all the existing rows, with the
# same verdict matrix and check names. The new job has no row to run.
default = run_plan()
assert default['test-build-matrix'] == ''
assert default['candidate-matrix'] == default['matrix']
assert default['test-shards-enabled'] == 'false'
assert [row['title'] for row in rows(default, 'matrix')] == ['Lint', 'Test', 'Bench']
assert prepared['name'] == 'Candidate ${{ matrix.title }}'
assert jobs['baseline']['name'] == 'Baseline ${{ matrix.title }}'
assert reconcile['name'] == '${{ matrix.title }}'
assert policy['name'] == 'PR Policy'
sharded = run_plan(**{'test-shards': '2'})
assert sharded['test-shards-enabled'] == 'true' and sharded['test-build-matrix'] == ''
assert rows(sharded, 'candidate-matrix') == rows(default, 'matrix')[::2]
assert run_plan(components='crates/*')['test-build-matrix'] == ''

# Opting in moves only the selected Test row, without changing its command,
# artifact identity, or verdict.
build = {'test-build-command': 'cargo nextest run --workspace --no-run'}
enabled = run_plan(**build)
assert enabled['matrix'] == default['matrix']
assert rows(enabled, 'test-build-matrix') == [rows(default, 'matrix')[1]]
assert rows(enabled, 'candidate-matrix') == rows(default, 'matrix')[::2]
assert enabled['test-command'] == 'review test --skip-lint'
only_test = run_plan(commands='test', **build)
assert only_test['candidate-matrix'] == '' and only_test['non-test-commands-enabled'] == 'true'
assert only_test['test-build-matrix'] == only_test['matrix']
assert run_plan(commands='lint', **build)['test-build-matrix'] == ''
run_plan(error='test-shards above 1', **build, **{'test-shards': '2'})
run_plan(error='differential-gating', **build, **{'differential-gating': 'true'})
run_plan(error='components', **build, components='crates/*')

for job, key in ((prepared, 'candidate-matrix'), (self_built, 'test-build-matrix')):
    assert job['strategy']['matrix'] == f'${{{{ fromJson(needs.plan.outputs.{key}) }}}}'
    assert f"needs.plan.outputs.{key} != ''" in job['if']
    assert jobs['plan']['outputs'][key] == f'${{{{ steps.plan.outputs.{key} }}}}'
assert prepared['needs'] == ['binary', 'plan'] and "needs.binary.result == 'success'" in prepared['if']
assert self_built['needs'] == ['plan']
assert self_built['name'].replace('${{ matrix.title }}', rows(enabled, 'test-build-matrix')[0]['title']) == 'Candidate Test'
assert self_built['timeout-minutes'] == prepared['timeout-minutes'] == 60
assert self_built['env']['NEXTEST_PROFILE'] == prepared['env']['NEXTEST_PROFILE']
assert self_built['env']['CARGO_TARGET_DIR'] == '${{ github.workspace }}/target'
assert self_built['steps'][:2] == prepared['steps'][:2]
steps = self_built['steps']
assert steps[-5:] == prepared['steps'][3:]
toolchain, nextest = steps[2:4]
build_step = next(step for step in steps if step.get('id') == 'candidate-binary')
resolve = next(step for step in steps if step.get('id') == 'source-cargo-cache')
restore = next(step for step in steps if step.get('id') == 'restore-source-cargo')
use_target = next(step for step in steps if step.get('name') == 'Use restored source target for candidate Test')
assert steps.index(toolchain) < steps.index(resolve) < steps.index(restore) < steps.index(use_target) < steps.index(build_step)
source_setup = yaml.safe_load((ROOT / 'action.yml').read_text())['runs']['steps']
source_resolver = next(step for step in source_setup if step.get('id') == 'source-cargo-cache')
source_restore = next(step for step in source_setup if step.get('id') == 'restore-source-cargo')
assert resolve['env'] == source_resolver['env']
resolver_script = 'scripts/' + source_resolver['run'].rsplit('/scripts/', 1)[1]
assert resolve['run'].split()[-1] == f'.homeboy-action/{resolver_script}'
assert restore['with'] == source_restore['with']
assert restore['uses'] == source_restore['uses']
assert [step for step in steps if step.get('uses', '').startswith('actions/cache')] == [restore]
# Prefix matches also restore artifacts; cache-hit alone reports only exact hits.
assert use_target['if'] == (
    "steps.restore-source-cargo.outcome == 'success' && steps.restore-source-cargo.outputs.cache-matched-key != ''"
)
assert toolchain['if'] == "inputs.rust-toolchain != ''"
assert toolchain['with']['toolchain'] == '${{ inputs.rust-toolchain }}'
assert toolchain['uses'].startswith('dtolnay/rust-toolchain@')
assert nextest['uses'] == 'taiki-e/install-action@nextest'
assert build_step['env'] == {
    'TEST_BUILD_COMMAND': '${{ inputs.test-build-command }}',
    'TEST_BUILD_BINARY_PATH': '${{ inputs.test-build-binary-path }}',
}
phase, provenance, upload, terminal = steps[-4:]
assert phase['uses'] == './.homeboy-action'
assert phase['with']['binary-path'] == '${{ steps.candidate-binary.outputs.binary-path }}'
assert upload['uses'].startswith('actions/upload-artifact@')
assert upload['with']['name'] == provenance['env']['PHASE_ARTIFACT_NAME']
assert "steps.provenance.outcome == 'success'" in upload['if']
assert "steps.provenance.outcome == 'success'" in terminal['if']
assert terminal['name'] == 'Fail candidate phase when terminal evidence is not pass'
identity_fields = {'CLI_REVISION': 'cli-revision', 'BINARY_SHA256': 'binary-sha256'}
for field, output in identity_fields.items():
    assert provenance['env'][field] == f'${{{{ steps.candidate-binary.outputs.{output} }}}}'

# Run the job's actual build step and manifest writer with a stand-in binary.
# Use a non-default path with spaces to exercise the path override and quoting.
with tempfile.TemporaryDirectory() as directory:
    work = Path(directory)
    (work / '.homeboy-action').symlink_to(ROOT, target_is_directory=True)
    binary = 'target/debug/local homeboy'
    fixture = "#!/usr/bin/env bash\n[ \"$1\" = --version ] && echo 'homeboy 1.2.3+fixture'\n"
    command = '\n'.join([
        'test "${CARGO_TARGET_DIR}" = "$PWD/target"',
        'test "${NEXTEST_PROFILE}" = pr',
        'mkdir -p "${CARGO_TARGET_DIR}/debug"',
        f'printf %s {shlex.quote(fixture)} > {shlex.quote(binary)}',
        f'chmod +x {shlex.quote(binary)}',
    ])
    output = work / 'outputs'
    env = dict(GITHUB_OUTPUT=str(output), CARGO_TARGET_DIR=str(work / 'target'), NEXTEST_PROFILE='pr')
    resolver_env = dict(env, SOURCE_PATH='.', SOURCE_BUILD_PROFILE='dev', XDG_CACHE_HOME=str(work / 'cache'))
    result = run_script(resolve['run'], work, **resolver_env)
    assert result.returncode == 0 and output.read_text() == 'enabled=false\n', result
    output.unlink()

    # Without a restore, the build uses a normal checkout target directory.
    result = run_script(build_step['run'], work, **env, TEST_BUILD_COMMAND=command, TEST_BUILD_BINARY_PATH=binary)
    assert result.returncode == 0, result
    assert (work / binary).is_file()
    (work / binary).unlink()
    (work / 'target/debug').rmdir()
    (work / 'target').rmdir()
    output.unlink()

    # Model the restored target and exercise the actual workflow handoff. The
    # build must see the cached file and the Test phase can use the same target.
    (work / 'Cargo.lock').touch()
    result = run_script(resolve['run'], work, **resolver_env)
    assert result.returncode == 0, result
    resolved = output.read_text()
    output.unlink()
    # Run the same resolver as Prepare, with no job-level target, to prove
    # the restore key, prefixes and cache paths are identical.
    result = run_script(
        f'env -u CARGO_TARGET_DIR bash .homeboy-action/{resolver_script}', work, **resolver_env,
    )
    assert result.returncode == 0 and output.read_text() == resolved, result
    output.unlink()
    source_target = Path(next(line.removeprefix('target-path=') for line in resolved.splitlines()
                              if line.startswith('target-path=')))
    source_target.mkdir(parents=True)
    (source_target / 'cached-artifact').touch()
    assert use_target['env']['SOURCE_TARGET_DIR'] == '${{ steps.source-cargo-cache.outputs.target-path }}'
    result = run_script(use_target['run'], work, **env, SOURCE_TARGET_DIR=str(source_target))
    assert result.returncode == 0 and not source_target.exists(), result
    command = 'test -f "${CARGO_TARGET_DIR}/cached-artifact"\n' + command
    for path in (binary, str(work / binary)):
        result = run_script(build_step['run'], work, **env, TEST_BUILD_COMMAND=command, TEST_BUILD_BINARY_PATH=path)
        assert result.returncode == 0, result
        outputs = dict(line.split('=', 1) for line in output.read_text().splitlines())
        assert outputs == {
            'binary-path': path,
            'binary-sha256': hashlib.sha256((work / binary).read_bytes()).hexdigest(),
            'cli-revision': 'homeboy 1.2.3+fixture',
        }
        output.unlink()
    result = run_script(
        'bash .homeboy-action/scripts/core/write-differential-phase-manifest.sh', work,
        PHASE='candidate', PHASE_ARTIFACT_NAME='fixture', REPOSITORY='example/repo',
        CANDIDATE_SHA='head', CHECKOUT_SHA='head', BASE_SHA='base', ACTION_REVISION='action',
        COMPONENT='fixture', COMMAND='review test', RESULTS='{"review test":"pass"}', RUN_ATTEMPT='1',
        **{field: outputs[key] for field, key in identity_fields.items()},
    )
    assert result.returncode == 0, result
    manifest = json.loads((work / 'differential-phase/candidate/manifest.json').read_text())
    assert manifest['cli_revision'] == outputs['cli-revision']
    assert manifest['binary_sha256'] == outputs['binary-sha256']
    for bad_command, bad_path in [('false', binary), ('true', 'absent')]:
        result = run_script(build_step['run'], work, **env, TEST_BUILD_COMMAND=bad_command, TEST_BUILD_BINARY_PATH=bad_path)
        assert result.returncode != 0 and not output.exists(), result

assert set(reconcile['needs']) == {'candidate', 'candidate-test-build', 'baseline', 'plan'}
assert reconcile['strategy']['matrix'] == '${{ fromJson(needs.plan.outputs.matrix) }}'
assert "needs.plan.outputs.non-test-commands-enabled == 'true'" in reconcile['if']
assert '!cancelled()' in reconcile['if']  # Do not implicitly skip on a cancelled dependency.
steps = reconcile['steps']
guard = next(step for step in steps if step.get('name') == 'Require successful self-built candidate Test')
assert guard['if'] == (
    "needs.plan.outputs.test-build-matrix != '' && matrix.command == needs.plan.outputs.test-command"
    " && needs.candidate-test-build.result != 'success'"
)
reconcile_step = next(step for step in steps if step.get('id') == 'reconcile')
assert steps.index(guard) < steps.index(reconcile_step) and 'if' not in reconcile_step
for status in ('failure', 'cancelled', 'skipped', ''):
    result = run_script(guard['run'], ROOT, CANDIDATE_TEST_RESULT=status)
    assert result.returncode != 0 and f'({status or "missing"})' in result.stdout, result
assert set(policy['needs']) == {'binary', 'candidate-test-build', 'reconcile', 'reconcile-test-shards', 'plan'}
assert "needs.reconcile.result == 'success'" in policy['if']

print('PASS: test-build-command runs candidate Test without waiting for the prepared binary')
