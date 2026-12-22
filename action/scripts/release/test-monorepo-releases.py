#!/usr/bin/env python3
"""Offline execution of the generated serial step contract."""
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name('run-monorepo-releases.py').resolve()
spec = importlib.util.spec_from_file_location('monorepo', SCRIPT)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def component_steps(steps):
    """The steps that release a component, without the provisioning-only ones."""
    return [s for s in steps if 'uses' in s and s['with']['commands'] == 'release']


# Stands in for the Homeboy CLI: --single-push releases every directory in one
# commit and one atomic push, a plain release commits and pushes one component,
# --head only finishes a tag.
FAKE_HOMEBOY = r"""#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
git = lambda *a: subprocess.run(['git', *a], check=True, capture_output=True, text=True).stdout.strip()
args = sys.argv[1:]
if '--help' in args:
    print('--head' if os.environ.get('OLD_HOMEBOY') else '--head --single-push')
    sys.exit()
output, args = args[1], args[3:]
def bump(path):
    name = pathlib.Path(path).name
    if name in os.environ.get('BROKEN', '').split():
        return {'component_id': name, 'status': 'failed', 'error': 'no version', 'result': None}
    tag = f'{name}-v1.1.0'
    pathlib.Path(path, 'VERSION').write_text('1.1.0')
    git('add', path)
    return {'component_id': name, 'status': 'pushed', 'error': None, 'result': {
        'new_version': '1.1.0', 'tag': tag, 'bump_type': 'minor'}}
if '--single-push' in args:
    if os.environ.get('REFUSE'):
        result = {'success': False, 'error': {'message': 'refused'}}
    else:
        items = [bump(path) for path in args[:args.index('--single-push')]]
        tags = [i['result']['tag'] for i in items if i['result']]
        names = [i['component_id'] for i in items if i['result']]
        git('commit', '-qm', 'release: ' + ', '.join(f'{name} v1.1.0' for name in names))
        for tag in tags:
            git('tag', tag)
        git('push', '--atomic', 'origin', 'HEAD:main', *tags)
        result = {'success': True, 'data': {'result': {'results': items}}}
elif '--head' in args:
    tag = f'{args[0]}-v1.1.0'
    assert tag in git('tag', '--points-at', 'HEAD').split()
    result = {'success': True, 'data': {'result': {
        'new_version': '1.1.0', 'tag': tag, 'bump_type': 'head'}}}
else:
    item = bump(args[args.index('--path') + 1])
    git('commit', '-qm', f"release({item['component_id']}): v1.1.0")
    git('tag', item['result']['tag'])
    git('push', '--atomic', 'origin', 'HEAD:main', item['result']['tag'])
    result = {'success': True, 'data': {'result': item['result']}}
pathlib.Path(output).write_text(json.dumps(result))
sys.exit(0 if result['success'] else 1)
"""


class Runner:
    """Executes a generated composite the way Actions does, on a real checkout."""

    def __init__(self, root, broken_publish=(), **env):
        self.root, self.broken_publish = Path(root), broken_publish
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        (bin_dir / 'homeboy').write_text(FAKE_HOMEBOY)
        (bin_dir / 'homeboy').chmod(0o755)
        self.repo, self.remote = self.root / 'repo', self.root / 'remote.git'
        self.git = lambda *a, cwd=self.repo: subprocess.run(
            ['git', *a], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()
        self.git('init', '-q', '--bare', '-b', 'main', str(self.remote), cwd=self.root)
        hook = self.remote / 'hooks' / 'post-receive'
        hook.parent.mkdir(exist_ok=True)
        hook.write_text('#!/bin/sh\ngrep refs/heads/main >> main-updates; true\n')
        hook.chmod(0o755)
        self.git('init', '-q', '-b', 'main', str(self.repo), cwd=self.root)
        self.git('config', 'user.email', 't@example.test')
        self.git('config', 'user.name', 'T')
        for name in 'abc':
            (self.repo / name).mkdir()
            (self.repo / name / 'homeboy.json').write_text(json.dumps({'id': name}))
        (self.repo / '.git/info/exclude').write_text('.homeboy-monorepo*/\n')
        self.git('add', '.')
        self.git('commit', '-qm', 'feat: init')
        self.git('remote', 'add', 'origin', str(self.remote))
        self.git('push', '-q', '-u', 'origin', 'main')
        (self.remote / 'main-updates').unlink()
        self.env = dict(os.environ, RELEASE_INPUTS=json.dumps({'components': 'all'}),
                        GITHUB_OUTPUT=str(self.root / 'output'), RUNNER_TEMP=str(self.root),
                        GITHUB_WORKSPACE=str(self.repo),
                        PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}", **env)
        for name in ('GITHUB_REPOSITORY', 'GITHUB_STEP_SUMMARY', 'GH_TOKEN'):
            self.env.pop(name, None)

    def script(self, command):
        return subprocess.run(['python3', str(SCRIPT), command], cwd=self.repo, env=self.env,
                              capture_output=True, text=True)

    def evaluate(self, expression, steps):
        def value(match):
            state = steps.get(match[1], {})
            return repr(state.get('outcome', '') if match[2] == 'outcome'
                        else state.get('outputs', {}).get(match[3], ''))
        code = re.sub(r'steps\.(\w+)\.(outcome|outputs\.([\w-]+))', value, expression)
        code = code.replace('!cancelled()', 'True').replace('always()', 'True')
        return eval(code.replace('&&', ' and ').replace('||', ' or '))

    def expand(self, text, steps):
        def value(match):
            if match[1].startswith('env.'):
                return ''
            found = self.evaluate(match[1], steps)
            return str(found).lower() if isinstance(found, bool) else found
        return re.sub(r'\$\{\{ (.*?) \}\}', value, text)

    def step(self, step, steps):
        """(succeeded, outputs) of one step."""
        output = self.root / 'step-output'
        output.write_text('')
        env = dict(self.env, GITHUB_OUTPUT=str(output))
        if 'uses' in step:
            given = {key: self.expand(value, steps) for key, value in step['with'].items()}
            if given['commands'] == 'none':
                return True, {}
            if given['release-head'] == 'true' and given['component'] in self.broken_publish:
                return False, {}
            command = ['bash', str(SCRIPT.with_name('run-release.sh'))]
            env.update(COMPONENT_DIR=given['component'], COMPONENT_NAME=given['component'],
                       RELEASE_HEAD=given['release-head'], RELEASE_SKIP_GITHUB_RELEASE='true')
        else:
            command = ['bash', '-c', step['run'].replace(module.SCRIPT, f'python3 {SCRIPT}')]
            env.update({key: self.expand(value, steps)
                        for key, value in step.get('env', {}).items()})
        done = subprocess.run(command, cwd=self.repo, env=env, capture_output=True, text=True)
        self.log += done.stdout + done.stderr
        return done.returncode == 0, dict(
            line.split('=', 1) for line in output.read_text().splitlines() if '=' in line)

    def release(self):
        """Run the whole monorepo job; returns (exit code, rows by component)."""
        self.log = ''
        generated = self.script('generate')
        assert generated.returncode == 0, generated.stderr
        action = json.loads((self.repo / '.homeboy-monorepo/action.yml').read_text())
        steps = {}
        for step in action['runs']['steps']:
            condition = step.get('if', '${{ True }}')[4:-3]
            if not self.evaluate(condition, steps):
                outcome, outputs = 'skipped', {}
            else:
                succeeded, outputs = self.step(step, steps)
                outcome = 'success' if succeeded else 'failure'
                assert succeeded or step.get('continue-on-error'), (step, self.log)
            if 'id' in step:
                steps[step['id']] = {'outcome': outcome, 'outputs': outputs}
        finished = self.script('finish')
        rows = json.loads((self.root / 'homeboy-monorepo-releases.json').read_text())
        return finished.returncode, {row['component']: row for row in rows}

    def main_updates(self):
        log = self.remote / 'main-updates'
        return len(log.read_text().splitlines()) if log.exists() else 0

    def remote_tags(self):
        return self.git('tag', '--merged', 'main', cwd=self.remote).split()


class SharedPushTests(unittest.TestCase):
    """homeboy#20998: one run moves the release branch once."""

    def runner(self, **options):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        return Runner(directory.name, **options)

    def test_components_release_with_one_update_of_main(self):
        run = self.runner()
        code, rows = run.release()
        self.assertEqual(code, 0, run.log)
        self.assertEqual(run.main_updates(), 1)
        self.assertEqual(run.remote_tags(), ['a-v1.1.0', 'b-v1.1.0', 'c-v1.1.0'])
        for name in 'abc':
            self.assertEqual(rows[name], {'component': name, 'released': True,
                                          'version': '1.1.0', 'tag': f'{name}-v1.1.0',
                                          'bump': 'minor', 'skipped_reason': ''})
        self.assertEqual(run.git('rev-parse', '--abbrev-ref', 'HEAD'), 'main')
        # One commit carries every tag.
        released = run.git('rev-parse', 'main', cwd=run.remote)
        self.assertEqual(run.git('log', '--format=%s', 'main', cwd=run.remote).splitlines(),
                         ['release: a v1.1.0, b v1.1.0, c v1.1.0', 'feat: init'])
        self.assertEqual(run.git('tag', '--points-at', released, cwd=run.remote).split(),
                         ['a-v1.1.0', 'b-v1.1.0', 'c-v1.1.0'])
        # That commit is no unreleased work, neither for catch-up nor the next run.
        self.assertEqual(run.script('catch-up').returncode, 0)
        catch_up = json.loads((run.repo / '.homeboy-monorepo-catch-up/action.yml').read_text())
        self.assertEqual(component_steps(catch_up['runs']['steps']), [])
        shutil.rmtree(run.repo / '.homeboy-monorepo')
        code, rows = run.release()
        self.assertEqual(code, 0, run.log)
        self.assertEqual({row['skipped_reason'] for row in rows.values()},
                         {'no-releasable-commits'})
        self.assertEqual(run.main_updates(), 1)
        self.assertEqual(run.git('rev-parse', 'main', cwd=run.remote), released)

    def test_failed_preparation_does_not_stop_the_others(self):
        run = self.runner(BROKEN='b')
        code, rows = run.release()
        self.assertEqual(code, 1)
        self.assertEqual(run.main_updates(), 1)
        self.assertEqual(run.remote_tags(), ['a-v1.1.0', 'c-v1.1.0'])
        self.assertEqual([rows[name]['released'] for name in 'abc'], [True, False, True])
        self.assertEqual(rows['b']['skipped_reason'], 'release-failed')

    def test_failure_after_the_push_is_reported_with_its_tag(self):
        run = self.runner(broken_publish=('b',))
        code, rows = run.release()
        self.assertEqual(code, 1)
        self.assertEqual([rows[name]['released'] for name in 'abc'], [True, False, True])
        self.assertEqual(rows['b']['skipped_reason'], 'release-failed')
        self.assertEqual(rows['b']['tag'], 'b-v1.1.0')

    def test_older_homeboy_releases_one_component_per_push(self):
        run = self.runner(OLD_HOMEBOY='1')
        code, rows = run.release()
        self.assertEqual(code, 0, run.log)
        self.assertEqual(run.main_updates(), 3)
        self.assertEqual(run.remote_tags(), ['a-v1.1.0', 'b-v1.1.0', 'c-v1.1.0'])
        self.assertTrue(all(row['released'] for row in rows.values()))

    def test_refused_shared_push_falls_back_to_one_component_per_push(self):
        run = self.runner(REFUSE='1')
        code, rows = run.release()
        self.assertEqual(code, 0, run.log)
        self.assertEqual(run.main_updates(), 3)

    def test_dry_run_never_plans_a_push(self):
        run = self.runner()
        run.env['RELEASE_INPUTS'] = json.dumps({'components': 'all', 'dry-run': True})
        self.assertEqual(run.script('generate').returncode, 0)
        action = json.loads((run.repo / '.homeboy-monorepo/action.yml').read_text())
        self.assertNotIn('prepare', [s.get('id') for s in action['runs']['steps']])
        self.assertEqual({s['with']['release-dry-run']
                          for s in component_steps(action['runs']['steps'])}, {'true'})


class MonorepoTests(unittest.TestCase):
    def test_serial_release_contract(self):
        old = Path.cwd()
        with tempfile.TemporaryDirectory() as tmp:
            os.chdir(tmp)
            try:
                subprocess.run(['git', 'init', '-q'], check=True)
                for directory in ('c-later', 'a-skip', 'b-fail'):
                    Path(directory).mkdir()
                    Path(directory, 'homeboy.json').write_text(json.dumps({'id': directory}))
                subprocess.run(['git', 'add', '.'], check=True)
                Path('untracked').mkdir()
                Path('untracked/homeboy.json').write_text('{"id":"ignored"}')
                env = dict(os.environ, RELEASE_INPUTS=json.dumps({'components': 'all'}),
                           GITHUB_OUTPUT=str(Path(tmp, 'output')), RUNNER_TEMP=tmp)
                subprocess.run(['python3', str(SCRIPT), 'generate'], env=env, check=True)
                action = json.loads(Path('.homeboy-monorepo/action.yml').read_text())
                release_steps = component_steps(action['runs']['steps'])
                self.assertEqual([s['with']['component'] for s in release_steps],
                                 ['a-skip', 'b-fail', 'c-later'])
                for step in release_steps:
                    self.assertTrue(step['continue-on-error'])
                    self.assertEqual(step['uses'], './.homeboy-action')
                    self.assertEqual(step['with']['commands'], 'release')
                    self.assertEqual(step['with']['release-skip-publish'], '')
                record_steps = [s for s in action['runs']['steps']
                                if s.get('name', '').startswith('Record ')]
                self.assertEqual(record_steps[0]['env']['RELEASE_BUMP_TYPE'],
                                 '${{ steps.component_0.outputs.release-bump-type }}')
                # Simulate Actions executing the interleaved record steps. The
                # final successful release must still be recorded after failure.
                for index, outcome in enumerate(('success', 'failure', 'success')):
                    subprocess.run(['python3', str(SCRIPT), 'record'], check=True,
                                   env=dict(env, COMPONENT_INDEX=str(index),
                                            COMPONENT_ID=release_steps[index]['with']['component'],
                                            OUTCOME=outcome, RELEASED=str(index == 2).lower(),
                                            RELEASE_VERSION='1.2.3' if index == 2 else '',
                                            RELEASE_TAG='c-later-v1.2.3' if index == 2 else '',
                                            RELEASE_BUMP_TYPE='minor' if index == 2 else '',
                                            SKIPPED_REASON='no-releasable-commits' if index == 0 else ''))
                completed = subprocess.run(['python3', str(SCRIPT), 'finish'], env=env)
                self.assertEqual(completed.returncode, 1)
                rows = json.loads(Path(tmp, 'homeboy-monorepo-releases.json').read_text())
                self.assertEqual(rows[0]['skipped_reason'], 'no-releasable-commits')
                self.assertEqual(rows[1]['skipped_reason'], 'release-failed')
                self.assertTrue(rows[2]['released'])
                self.assertEqual(rows[2]['bump'], 'minor')
                self.assertEqual(rows[0]['bump'], '')
                # Only the landed release is exposed for dispatch, even though
                # a sibling failed and the serial step exits non-zero.
                Path(tmp, 'output').write_text('')
                subprocess.run(['python3', str(SCRIPT), 'released'], check=True,
                               env=dict(env, DRY_RUN='false'), capture_output=True)
                self.assertIn('released=[{"component":"c-later","version":"1.2.3",'
                              '"tag":"c-later-v1.2.3","bump":"minor"}]',
                              Path(tmp, 'output').read_text())
                self.assertIn('released-count=1', Path(tmp, 'output').read_text())
                # A no-op alone is successful.
                Path('.homeboy-monorepo/components.json').write_text(json.dumps([{'component': 'a-skip'}]))
                self.assertEqual(subprocess.run(['python3', str(SCRIPT), 'finish'], env=env).returncode, 0)
            finally:
                os.chdir(old)

    def test_invalid_mode(self):
        with tempfile.TemporaryDirectory() as tmp:
            for inputs in ({'components': ''}, {'components': 'changed'},
                           {'components': 'all', 'component': 'one'}):
                result = subprocess.run(['python3', str(SCRIPT), 'generate'], cwd=tmp,
                                        env=dict(os.environ, RELEASE_INPUTS=json.dumps(inputs)),
                                        capture_output=True)
                self.assertNotEqual(result.returncode, 0)


    def test_components_unchanged_since_their_tag_get_no_release_step(self):
        old = Path.cwd()
        with tempfile.TemporaryDirectory() as tmp:
            os.chdir(tmp)
            try:
                git = lambda *a: subprocess.run(['git', *a], check=True, capture_output=True)
                git('init', '-q')
                git('config', 'user.email', 't@example.test')
                git('config', 'user.name', 'T')
                for directory in ('changed', 'quiet', 'untagged'):
                    Path(directory).mkdir()
                    Path(directory, 'homeboy.json').write_text(json.dumps({'id': directory}))
                git('add', '.')
                git('commit', '-qm', 'init')
                git('tag', 'changed-v1.0.0')
                git('tag', 'quiet-v1.0.0')
                git('tag', 'quiet-v0.9.0')
                Path('changed/file.php').write_text('<?php')
                git('add', '.')
                git('commit', '-qm', 'feat: change')
                env = dict(os.environ, RELEASE_INPUTS=json.dumps({'components': 'all'}),
                           GITHUB_OUTPUT=str(Path(tmp, 'output')), RUNNER_TEMP=tmp)
                env.pop('GITHUB_REPOSITORY', None)  # no release API lookups
                subprocess.run(['python3', str(SCRIPT), 'generate'], env=env, check=True)
                action = json.loads(Path('.homeboy-monorepo/action.yml').read_text())
                release_steps = component_steps(action['runs']['steps'])
                self.assertEqual([s['with']['component'] for s in release_steps],
                                 ['changed', 'untagged'])
                for index, component in ((0, 'changed'), (2, 'untagged')):
                    subprocess.run(['python3', str(SCRIPT), 'record'], check=True,
                                   env=dict(env, COMPONENT_INDEX=str(index), COMPONENT_ID=component,
                                            OUTCOME='success', RELEASED='false',
                                            SKIPPED_REASON='no-releasable-commits'))
                self.assertEqual(subprocess.run(['python3', str(SCRIPT), 'finish'], env=env).returncode, 0)
                rows = json.loads(Path(tmp, 'homeboy-monorepo-releases.json').read_text())
                self.assertEqual([r['component'] for r in rows], ['changed', 'quiet', 'untagged'])
                self.assertEqual(rows[1]['skipped_reason'], 'no-releasable-commits')
            finally:
                os.chdir(old)

    def test_unchanged_component_whose_release_lost_its_assets_is_finished_at_its_tag(self):
        old = Path.cwd()
        with tempfile.TemporaryDirectory() as tmp:
            os.chdir(tmp)
            try:
                git = lambda *a: subprocess.run(['git', *a], check=True, capture_output=True)
                git('init', '-q', '-b', 'main')
                git('config', 'user.email', 't@example.test')
                git('config', 'user.name', 'T')
                for directory in ('broken', 'assetless', 'healthy'):
                    Path(directory).mkdir()
                    Path(directory, 'homeboy.json').write_text(json.dumps({'id': directory}))
                git('add', '.')
                git('commit', '-qm', 'init')
                for name in ('broken', 'assetless', 'healthy'):
                    git('tag', f'{name}-v1.0.0')
                Path('broken/file.php').write_text('<?php')
                Path('assetless/file.txt').write_text('x')
                Path('healthy/file.php').write_text('<?php')
                git('add', '.')
                git('commit', '-qm', 'fix: ship')
                for name in ('broken', 'assetless', 'healthy'):
                    git('tag', f'{name}-v1.0.1')
                # broken: v1.0.1 lost its zip (a 502 mid-upload), v1.0.0 had one.
                # assetless: never publishes assets. healthy: has its asset.
                counts = {'broken-v1.0.1': 0, 'broken-v1.0.0': 1, 'assetless-v1.0.1': 0,
                          'assetless-v1.0.0': 0, 'healthy-v1.0.1': 1, 'healthy-v1.0.0': 1}
                bin_dir = Path(tmp, 'bin')
                bin_dir.mkdir()
                gh = bin_dir / 'gh'
                gh.write_text('#!/usr/bin/env python3\nimport json, sys\n'
                              f'counts = {json.dumps(counts)}\n'
                              'tag = sys.argv[2].rsplit("/", 1)[1]\n'
                              'print(counts[tag])\n')
                gh.chmod(0o755)
                env = dict(os.environ, RELEASE_INPUTS=json.dumps({'components': 'all'}),
                           GITHUB_OUTPUT=str(Path(tmp, 'output')), RUNNER_TEMP=tmp,
                           GITHUB_REPOSITORY='owner/repo',
                           PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}")
                subprocess.run(['python3', str(SCRIPT), 'generate'], env=env, check=True,
                               capture_output=True)
                steps = json.loads(Path('.homeboy-monorepo/action.yml').read_text())['runs']['steps']
                release_steps = [s for s in steps if 'uses' in s]
                self.assertEqual([s['with']['component'] for s in release_steps], ['broken'])
                self.assertEqual(release_steps[0]['with']['release-head'], 'true')
                names = [s.get('name', s.get('id')) for s in steps]
                self.assertEqual(names, ['Check out broken-v1.0.1 to finish it', 'component_1',
                                         'Record broken', 'Return to main'])
                self.assertIn('refs/tags/broken-v1.0.1', steps[0]['run'])
                self.assertEqual(steps[3]['if'], '${{ always() }}')
                self.assertEqual(steps[2]['env']['REPAIRED_TAG'], 'broken-v1.0.1')
                subprocess.run(['python3', str(SCRIPT), 'record'], check=True,
                               env=dict(env, **{**steps[2]['env'], 'OUTCOME': 'success',
                                                'RELEASED': 'true', 'RELEASE_VERSION': '1.0.1',
                                                'RELEASE_TAG': '', 'SKIPPED_REASON': ''}))
                self.assertEqual(subprocess.run(['python3', str(SCRIPT), 'finish'], env=env,
                                                capture_output=True).returncode, 0)
                rows = {r['component']: r for r in
                        json.loads(Path(tmp, 'homeboy-monorepo-releases.json').read_text())}
                self.assertTrue(rows['broken']['released'])
                self.assertTrue(rows['broken']['repaired'])
                self.assertEqual(rows['broken']['tag'], 'broken-v1.0.1')
                for name in ('assetless', 'healthy'):
                    self.assertEqual(rows[name]['skipped_reason'], 'no-releasable-commits')
            finally:
                os.chdir(old)

    def test_pushed_release_without_a_github_release_is_finished_on_a_later_run(self):
        missing = module.MISSING
        cases = [
            # (counts for newest, previous; only tag is a release commit) -> repaired
            ((missing, 1), None, True),
            ((missing, 0), None, True),
            ((missing, missing), None, False),  # never creates GitHub Releases
            ((None, 1), None, False),
            ((missing,), 'release(x): v1.0.0', True),
            ((missing,), 'release: w v2.0.0, x v1.0.0', True),
            ((missing,), 'chore: tag by hand', False),
        ]
        for counts, subject, repaired in cases:
            with self.subTest(counts=counts, subject=subject):
                tags = ['x-v1.0.1', 'x-v1.0.0'][:len(counts)]
                with mock.patch.object(module, 'release_tags', return_value=tags), \
                     mock.patch.object(module, 'release_asset_count',
                                       side_effect=dict(zip(tags, counts)).get), \
                     mock.patch.object(module.subprocess, 'run',
                                       return_value=mock.Mock(stdout=subject)):
                    self.assertEqual(module.incomplete_release('x'),
                                     tags[0] if repaired else None)

    def test_commit_landing_mid_run_never_ends_success_half_released(self):
        """homeboy#20795: users was planned, events was not; a commit touching
        both landed mid-run and users released it at the moved tip."""
        old = Path.cwd()
        with tempfile.TemporaryDirectory() as tmp:
            os.chdir(tmp)
            try:
                git = lambda *a: subprocess.run(['git', *a], check=True, capture_output=True)
                git('init', '-q', '-b', 'main')
                git('config', 'user.email', 't@example.test')
                git('config', 'user.name', 'T')
                for directory in ('events', 'users'):
                    Path(directory).mkdir()
                    Path(directory, 'homeboy.json').write_text(json.dumps({'id': directory}))
                git('add', '.')
                git('commit', '-qm', 'init')
                git('tag', 'events-v1.0.0')
                git('tag', 'users-v1.0.0')
                Path('users/a.php').write_text('<?php')
                git('add', '.')
                git('commit', '-qm', 'fix: users only')
                env = dict(os.environ, RELEASE_INPUTS=json.dumps({'components': 'all'}),
                           GITHUB_OUTPUT=str(Path(tmp, 'output')), RUNNER_TEMP=tmp)
                env.pop('GITHUB_REPOSITORY', None)
                run = lambda command, **extra: subprocess.run(
                    ['python3', str(SCRIPT), command], env=dict(env, **extra),
                    capture_output=True, text=True)
                self.assertEqual(run('generate').returncode, 0)
                steps = json.loads(Path('.homeboy-monorepo/action.yml').read_text())['runs']['steps']
                self.assertEqual([s['with']['component'] for s in steps if 'uses' in s], ['users'])
                # A commit touching both lands; the users step fast-forwards to
                # it and releases users on top of it.
                Path('events/new.php').write_text('<?php function added() {}')
                Path('users/a.php').write_text('<?php added();')
                git('add', '.')
                git('commit', '-qm', 'feat: users calls new events function')
                Path('users/CHANGELOG.md').write_text('1.1.0')
                git('add', '.')
                git('commit', '-qm', 'release: users v1.1.0')
                git('tag', 'users-v1.1.0')

                def record(index, component, version):
                    self.assertEqual(run('record', COMPONENT_INDEX=str(index),
                                         COMPONENT_ID=component, OUTCOME='success',
                                         RELEASED='true', RELEASE_VERSION=version,
                                         RELEASE_TAG=f'{component}-v{version}',
                                         RELEASE_BUMP_TYPE='minor',
                                         SKIPPED_REASON='').returncode, 0)

                record(1, 'users', '1.1.0')
                # Catch-up schedules events at the moved tip.
                self.assertEqual(run('catch-up').returncode, 0)
                catch_up = json.loads(
                    Path('.homeboy-monorepo-catch-up/action.yml').read_text())['runs']['steps']
                self.assertEqual([s['with']['component'] for s in catch_up if 'uses' in s],
                                 ['events'])
                # Without the events release, the run must not report success.
                finished = run('finish')
                self.assertEqual(finished.returncode, 1, finished.stderr)
                rows = {r['component']: r for r in
                        json.loads(Path(tmp, 'homeboy-monorepo-releases.json').read_text())}
                self.assertTrue(rows['users']['released'])
                self.assertFalse(rows['events']['released'])
                self.assertEqual(rows['events']['skipped_reason'], 'changed-mid-run')
                self.assertEqual(len(rows['events']['unreleased_commits']), 1)
                # Once the catch-up step releases events, the run is consistent.
                Path('events/CHANGELOG.md').write_text('1.1.0')
                git('add', '.')
                git('commit', '-qm', 'release: events v1.1.0')
                git('tag', 'events-v1.1.0')
                record(0, 'events', '1.1.0')
                finished = run('finish')
                self.assertEqual(finished.returncode, 0, finished.stderr)
                rows = json.loads(Path(tmp, 'homeboy-monorepo-releases.json').read_text())
                self.assertEqual([(r['component'], r['released']) for r in rows],
                                 [('events', True), ('users', True)])
                # Nothing is left for a further catch-up pass.
                self.assertEqual(run('catch-up').returncode, 0)
                catch_up = json.loads(
                    Path('.homeboy-monorepo-catch-up/action.yml').read_text())['runs']['steps']
                self.assertEqual([s for s in catch_up if 'uses' in s], [])
            finally:
                os.chdir(old)

if __name__ == '__main__':
    unittest.main()
