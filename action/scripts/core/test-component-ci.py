#!/usr/bin/env python3
"""Targeted executable matrix/aggregate tests and workflow wiring contracts."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import yaml

ROOT = Path(__file__).resolve().parents[2]
workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
jobs = workflow['jobs']

with tempfile.TemporaryDirectory() as directory:
    tmp = Path(directory)
    subprocess.run(['git', 'init', '-q', directory], check=True)
    (tmp / 'plugins/example').mkdir(parents=True)
    (tmp / 'bin').mkdir()
    for path, identity in [('.', 'network'), ('plugins/example', 'plugin-id')]:
        (tmp / path / 'homeboy.json').write_text(json.dumps({'id': identity}))
    stub = tmp / 'bin/homeboy'
    stub.write_text('#!/usr/bin/env python3\nimport os,json,sys\n'
                    'open("args.json","w").write(json.dumps(sys.argv[1:]))\n'
                    'print(os.environ["DETECTED_MATRIX"])\n')
    stub.chmod(0o755)
    env = dict(os.environ, PATH=f'{tmp}/bin:' + os.environ['PATH'],
               GITHUB_OUTPUT=str(tmp / 'output'), COMPONENTS='changed',
               BASE_SHA='base', HEAD_SHA='head', GITHUB_EVENT_NAME='push',
               SHARED_PATHS='.github/**\ntooling/**')

    def plan(matrix, success=True):
        (tmp / 'output').unlink(missing_ok=True)
        env['DETECTED_MATRIX'] = json.dumps(matrix)
        result = subprocess.run(['python3', str(ROOT / 'scripts/core/plan-components.py')],
                                cwd=tmp, env=env, capture_output=True, text=True)
        assert (result.returncode == 0) == success, result.stderr
        if success:
            return dict(line.split('=', 1) for line in (tmp / 'output').read_text().splitlines())

    matrix = {'include': [{'component': 'plugin-id', 'path': 'plugins/example'},
                          {'component': 'network', 'path': '.'}]}
    output = plan(matrix)
    assert json.loads(output['matrix']) == matrix
    assert output['enabled'] == 'true'
    assert json.loads((tmp / 'args.json').read_text()) == [
        'component', 'changed', '--base', 'base', '--head', 'head', '--path', '.',
        '--format', 'matrix', '--shared-path', '.github/**', '--shared-path', 'tooling/**']
    assert plan({'include': []})['enabled'] == 'false'
    plan({'include': [{'component': 'wrong', 'path': 'plugins/example'}]}, False)
    plan({'include': [{'component': 'network', 'path': '../'}]}, False)
    plan({'include': [matrix['include'][0]] * 2}, False)
    plan({'bogus': []}, False)
    env['BASE_SHA'] = ''
    plan(matrix, False)
    env['BASE_SHA'] = '0' * 40
    plan({'include': []})
    assert json.loads((tmp / 'args.json').read_text())[3] != '0' * 40
    # Real diverged history, with a stub detector: no homeboy binary required.
    def git(*args):
        return subprocess.check_output(['git', '-c', 'user.name=Test', '-c',
                                        'user.email=test@example.com', *args],
                                       cwd=tmp, text=True).strip()

    git('commit', '-q', '--allow-empty', '-m', 'branch point')
    branch_point = git('rev-parse', 'HEAD')
    git('commit', '-q', '--allow-empty', '-m', 'candidate')
    head = git('rev-parse', 'HEAD')
    git('checkout', '-q', '--detach', branch_point)
    git('commit', '-q', '--allow-empty', '-m', 'base advanced')
    base_tip = git('rev-parse', 'HEAD')
    assert base_tip != branch_point
    # Leave HEAD at the base tip to verify the explicit HEAD_SHA is used.
    env.update(BASE_SHA=base_tip, HEAD_SHA=head)
    for event in ('pull_request', 'pull_request_target', 'merge_group', 'push'):
        env['GITHUB_EVENT_NAME'] = event
        plan(matrix)
        args = json.loads((tmp / 'args.json').read_text())
        assert args[3] == (base_tip if event == 'push' else branch_point)
        assert args[5] == head
    # Direct-only narrows pull requests alone; shared paths are still forwarded.
    for direct_only in ('true', 'false'):
        env['PULL_REQUEST_DIRECT_ONLY'] = direct_only
        for event in ('pull_request', 'pull_request_target', 'push', 'merge_group'):
            env['GITHUB_EVENT_NAME'] = event
            plan(matrix)
            args = json.loads((tmp / 'args.json').read_text())
            assert ('--direct-only' in args) == (
                direct_only == 'true' and event.startswith('pull_request')), (event, args)
            assert args.count('--shared-path') == 2
    # A detector that, like the CLI, lets a shared path outrank --direct-only.
    recording_stub = stub.read_text()
    stub.write_text('''#!/usr/bin/env python3
import fnmatch, json, subprocess, sys
args = sys.argv[1:]
value = lambda flag: args[args.index(flag) + 1]
shared = [args[i + 1] for i, arg in enumerate(args) if arg == '--shared-path']
changed = subprocess.check_output(['git', 'diff', '--name-only', value('--base'), value('--head')], text=True).split()
rows = [{'component': 'plugin-id', 'path': 'plugins/example'}, {'component': 'network', 'path': '.'}]
everything = '--direct-only' not in args or any(fnmatch.fnmatch(c, s) for c in changed for s in shared)
print(json.dumps({'include': rows if everything else rows[:1]}))
''')
    env.update(PULL_REQUEST_DIRECT_ONLY='true', GITHUB_EVENT_NAME='pull_request')
    git('checkout', '-q', '--detach', branch_point)
    for changed_path, expected in [('plugins/example/plugin.php', matrix['include'][:1]),
                                   ('tooling/lint.json', matrix['include'])]:
        (tmp / changed_path).parent.mkdir(exist_ok=True)
        (tmp / changed_path).write_text('changed')
        git('add', changed_path)
        git('commit', '-q', '-m', changed_path)
        env.update(BASE_SHA=git('rev-parse', 'HEAD^'), HEAD_SHA=git('rev-parse', 'HEAD'))
        assert json.loads(plan(None)['matrix'])['include'] == expected
    stub.write_text(recording_stub)
    env['GITHUB_EVENT_NAME'] = 'pull_request'
    env['BASE_SHA'] = 'missing-base'
    plan(matrix, False)
    env['BASE_SHA'] = ''
    plan(matrix, False)

    env['COMPONENTS'] = 'all'
    all_rows = json.loads(plan(None)['matrix'])['include']
    assert sorted(all_rows, key=lambda row: row['component']) == sorted(matrix['include'], key=lambda row: row['component'])
    # All mode also works without a root manifest and ignores untracked tooling.
    (tmp / 'homeboy.json').unlink()
    (tmp / '.gitignore').write_text('ignored/\n')
    (tmp / 'ignored').mkdir()
    (tmp / 'ignored/homeboy.json').write_text('{"id":"not-a-target"}')
    assert json.loads(plan(None)['matrix']) == {'include': [matrix['include'][0]]}
    env['COMPONENTS'] = 'invalid'
    plan(matrix, False)

aggregate = jobs['components-result']
assert aggregate['name'] == 'Components'
assert 'always()' in aggregate['if']
assert aggregate['needs'] == ['plan', 'detect-components', 'component-ci']
script = aggregate['steps'][0]['run']
for plan_result, detection, enabled, component, success in [
    ('success', 'success', 'true', 'success', True),
    ('success', 'success', 'false', 'skipped', True),
    ('success', 'success', 'true', 'failure', False),
    ('success', 'success', 'true', 'cancelled', False),
    ('success', 'success', 'true', 'skipped', False),
    ('success', 'failure', '', 'skipped', False),
    ('failure', 'skipped', '', 'skipped', False),
    ('failure', 'success', 'false', 'skipped', False),
    ('success', 'success', 'false', 'failure', False),
]:
    result = subprocess.run(['bash', '-e', '-o', 'pipefail', '-c', script], env=dict(
        os.environ, PLAN_RESULT=plan_result, DETECT_RESULT=detection,
        ENABLED=enabled, COMPONENT_RESULT=component))
    assert (result.returncode == 0) == success

component_job = jobs['component-ci']
assert component_job['strategy']['fail-fast'] is False
assert "outputs.enabled == 'true'" in component_job['if']
step = next(step for step in component_job['steps'] if step.get('uses') == './.homeboy-action')
assert step['with']['component'] == '${{ matrix.path }}'
for name in ['commands', 'extension', 'auto-setup', 'php-version', 'node-version',
             'differential-gating', 'baseline-commands', 'source', 'version']:
    assert step['with'][name] == '${{ inputs.' + name + ' }}'
assert step['with']['pr-policy-merge'] == 'false'
assert '0.565.9' in str(jobs['detect-components'])
direct_only_input = workflow.get('on', workflow.get(True))['workflow_call']['inputs']['pull-request-direct-only']
assert (direct_only_input['type'], direct_only_input['default']) == ('boolean', False)
detect = next(step for step in jobs['detect-components']['steps'] if step.get('id') == 'detect')
assert detect['env']['BASE_SHA'] == '${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha || github.event.before }}'
assert detect['env']['HEAD_SHA'] == '${{ github.event.pull_request.head.sha || github.event.merge_group.head_sha || github.sha }}'
assert detect['env']['PULL_REQUEST_DIRECT_ONLY'] == '${{ inputs.pull-request-direct-only }}'
checkout = jobs['detect-components']['steps'][0]
assert checkout['with']['fetch-depth'] == 0
assert checkout['with']['ref'] == '${{ github.event.pull_request.head.sha || github.sha }}'
assert any(step.get('id') == 'prepare-detection' for step in jobs['detect-components']['steps'])
assert "inputs.components == ''" in jobs['binary']['if']
planner = jobs['plan']['steps'][-1]
assert planner['env']['COMMANDS'] == "${{ inputs.components == '' && inputs.commands || '' }}"
# Original per-component jobs still consume the original single input.
for job in ['candidate', 'baseline']:
    for step in jobs[job]['steps']:
        if step.get('uses') == './.homeboy-action':
            assert step['with']['component'] == '${{ inputs.component }}'
print('PASS: component matrix, empty matrix, aggregate verdicts, per-directory wiring, and single-component path')
