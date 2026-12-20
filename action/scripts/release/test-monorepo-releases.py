#!/usr/bin/env python3
"""Offline execution of the generated serial step contract."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('run-monorepo-releases.py').resolve()
spec = importlib.util.spec_from_file_location('monorepo', SCRIPT)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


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
                release_steps = [s for s in action['runs']['steps'] if 'uses' in s]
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
                release_steps = [s for s in action['runs']['steps'] if 'uses' in s]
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
