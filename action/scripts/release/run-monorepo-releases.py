#!/usr/bin/env python3
"""Generate a serial local composite, reusing the complete per-component action.

A matrix cannot share a moving checkout. A generated composite can, while still
using the action's runtime setup, credentials cleanup, publishing and verification.
"""
import json
import os
from pathlib import Path
import subprocess
import sys


def discover():
    names = subprocess.check_output(['git', 'ls-files', '-z']).decode().split('\0')
    rows = []
    identities = set()
    for name in sorted(set(names)):
        path = Path(name)
        if path.name != 'homeboy.json' or not path.is_file():
            continue
        identity = json.loads(path.read_text())['id']
        if not isinstance(identity, str) or not identity or '\n' in identity:
            raise ValueError(f'Invalid component id in {name}')
        if identity in identities:
            raise ValueError(f'Duplicate component id: {identity}')
        identities.add(identity)
        rows.append({'component': identity, 'path': path.parent.as_posix()})
    return rows


def release_tags(identity):
    """<id>-vX.Y.Z tags reachable from HEAD, newest first."""
    found = subprocess.run(
        ['git', 'tag', '--merged', 'HEAD', '--list', f'{identity}-v*', '--sort=-v:refname'],
        capture_output=True, text=True)
    return found.stdout.split() if found.returncode == 0 else []


def last_tag(identity):
    """The newest <id>-vX.Y.Z tag reachable from HEAD, or None."""
    tags = release_tags(identity)
    return tags[0] if tags else None


def release_asset_count(tag):
    """Asset count of the GitHub Release for tag, or None when unknown."""
    repository = os.environ.get('GITHUB_REPOSITORY', '')
    if not repository:
        return None
    try:
        found = subprocess.run(
            ['gh', 'api', f'repos/{repository}/releases/tags/{tag}', '--jq', '.assets | length'],
            capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if found.returncode != 0:
        return None
    try:
        return int(found.stdout.strip())
    except ValueError:
        return None


def incomplete_release(identity):
    """The newest tag when its GitHub Release lost its assets, else None.

    A transient GitHub error mid-upload can leave a published release with no
    assets (homeboy#20725). The tag exists, so the component looks unchanged and
    would be skipped forever while release-sourced deploys refuse the release.
    Only a release whose predecessor did carry assets counts, so components that
    never publish assets are left alone. Unknown API state never triggers a repair.
    """
    tags = release_tags(identity)
    if len(tags) < 2:
        return None
    if release_asset_count(tags[0]) != 0:
        return None
    previous = release_asset_count(tags[1])
    return tags[0] if previous else None


def unchanged_since_release(row):
    """True when nothing under the component's path changed since its last tag.

    Running the full action for such a component only to learn
    no-releasable-commits costs about a minute of setup each, which made a
    no-op monorepo release run take ~28 minutes. Components with no tag yet,
    or with any commit since their tag, still go through Homeboy, which keeps
    the final say on what is releasable.
    """
    tag = last_tag(row['component'])
    if tag is None:
        return False
    log = subprocess.check_output(
        ['git', 'log', '--format=%H', f'{tag}..HEAD', '--', row['path']]).decode()
    return not log.strip()


def generate():
    inputs = json.loads(os.environ['RELEASE_INPUTS'])
    if inputs['components'] != 'all' or inputs.get('component'):
        raise ValueError('Use components: all without a component override')
    directory = Path('.homeboy-monorepo')
    directory.mkdir(exist_ok=True)
    rows = discover()
    (directory / 'components.json').write_text(json.dumps(rows))
    steps = []
    script = 'python3 .homeboy-action/scripts/release/run-monorepo-releases.py'
    repairs = []

    def release_steps(index, row, repair_tag=None):
        step_id = f'component_{index}'
        action_inputs = {key: inputs.get(key, '') for key in (
            'args', 'extension', 'extension-ref', 'php-version', 'node-version',
            'execution-timeout-seconds', 'config-dir', 'release-branch',
            'release-skip-publish', 'release-skip-github-release')}
        action_inputs.update({
            'commands': 'release', 'component': row['path'],
            'release-dry-run': inputs.get('dry-run', False),
            'ssh-key': '${{ env.MONOREPO_SSH_KEY }}',
            'ssh-known-hosts': inputs.get('publisher-known-hosts', ''),
            'ssh-require-known-hosts': 'true',
            'npm-token': '${{ env.MONOREPO_NPM_TOKEN }}',
            'app-token': '${{ env.MONOREPO_APP_TOKEN }}',
        })
        if repair_tag:
            action_inputs['release-head'] = True
        # Composite inputs are strings, including booleans from workflow_call.
        action_inputs = {k: str(v).lower() if isinstance(v, bool) else v
                         for k, v in action_inputs.items()}
        out = []
        if repair_tag:
            out.append({'name': f'Check out {repair_tag} to finish it', 'shell': 'bash',
                        'if': '${{ !cancelled() }}',
                        'run': f'git checkout --quiet --detach "refs/tags/{repair_tag}"'})
        out.append({'id': step_id, 'uses': './.homeboy-action',
                    'continue-on-error': True, 'with': action_inputs})
        env = {'COMPONENT_INDEX': str(index), 'COMPONENT_ID': row['component'],
               'OUTCOME': '${{ steps.' + step_id + '.outcome }}'}
        for key in ('released', 'release-version', 'release-tag', 'release-bump-type',
                    'skipped-reason'):
            env[key.upper().replace('-', '_')] = '${{ steps.' + step_id + '.outputs.' + key + ' }}'
        if repair_tag:
            env['REPAIRED_TAG'] = repair_tag
        out.append({'name': 'Record ' + row['component'], 'if': '${{ !cancelled() }}',
                    'shell': 'bash', 'env': env, 'run': script + ' record'})
        if repair_tag:
            out.append({'name': f'Return to {branch}', 'shell': 'bash', 'if': '${{ always() }}',
                        'run': f'git checkout --quiet "{branch}"'})
        return out

    branch = subprocess.run(['git', 'rev-parse', '--abbrev-ref', 'HEAD'],
                            capture_output=True, text=True).stdout.strip() or 'HEAD'
    for index, row in enumerate(rows):
        if unchanged_since_release(row):
            repair_tag = incomplete_release(row['component'])
            if repair_tag:
                print(f'{row["component"]}: release {repair_tag} has no assets; finishing it '
                      'at its tag after the other components', file=sys.stderr)
                repairs.append((index, row, repair_tag))
                continue
            (directory / f'result-{index}.json').write_text(json.dumps({
                'failed': False,
                'result': {'component': row['component'], 'released': False, 'version': '',
                           'tag': '', 'bump': '', 'skipped_reason': 'no-releasable-commits'}}))
            continue
        steps.extend(release_steps(index, row))
    # Repairs move the shared checkout to an old tag, so they run last.
    for index, row, repair_tag in repairs:
        steps.extend(release_steps(index, row, repair_tag))
    steps.append({'id': 'aggregate', 'if': '${{ !cancelled() }}', 'shell': 'bash',
                  'run': script + ' finish'})
    action = {'name': 'Serial monorepo releases', 'description': 'Release all tracked components',
              'outputs': {'results': {'description': 'Component release results',
                                     'value': '${{ steps.aggregate.outputs.results }}'}},
              'runs': {'using': 'composite', 'steps': steps}}
    # JSON is YAML, without a third-party serialization dependency.
    (directory / 'action.yml').write_text(json.dumps(action, indent=2))


def record():
    failed = os.environ['OUTCOME'] != 'success'
    result = {'component': os.environ['COMPONENT_ID'],
              'released': not failed and os.environ.get('RELEASED') == 'true',
              'version': os.environ.get('RELEASE_VERSION', ''),
              'tag': os.environ.get('RELEASE_TAG', ''),
              'bump': os.environ.get('RELEASE_BUMP_TYPE', ''),
              'skipped_reason': ('release-failed' if failed else
                                 os.environ.get('SKIPPED_REASON', ''))}
    if os.environ.get('REPAIRED_TAG'):
        result['repaired'] = True
        result['tag'] = result['tag'] or os.environ['REPAIRED_TAG']
    Path(f".homeboy-monorepo/result-{os.environ['COMPONENT_INDEX']}.json").write_text(
        json.dumps({'failed': failed, 'result': result}))


def finish():
    rows = json.loads(Path('.homeboy-monorepo/components.json').read_text())
    results, failed = [], False
    for index, row in enumerate(rows):
        path = Path(f'.homeboy-monorepo/result-{index}.json')
        item = json.loads(path.read_text()) if path.exists() else {
            'failed': True, 'result': {'component': row['component'], 'released': False,
                                     'version': '', 'tag': '', 'bump': '',
                                     'skipped_reason': 'result-missing'}}
        failed |= item['failed']
        results.append(item['result'])
    payload = json.dumps(results, separators=(',', ':'))
    Path(os.environ['RUNNER_TEMP'], 'homeboy-monorepo-releases.json').write_text(payload)
    with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
        output.write('results=' + payload + '\n')
    print(payload)
    return int(failed)


def released():
    """Expose only the components this run actually released, for dispatch.

    Reads the aggregate file rather than the composite output so a component
    failure (which fails the serial step) still dispatches every release that
    did land. A dry run never reports a release: nothing was tagged.
    """
    path = Path(os.environ['RUNNER_TEMP'], 'homeboy-monorepo-releases.json')
    rows = json.loads(path.read_text()) if path.exists() else []
    if os.environ.get('DRY_RUN', 'false') == 'true':
        rows = []
    picked = [{key: row.get(key, '') for key in ('component', 'version', 'tag', 'bump')}
              for row in rows if row.get('released') is True and row.get('tag')]
    payload = json.dumps(picked, separators=(',', ':'))
    with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
        output.write('released=' + payload + '\n')
        output.write('released-count=' + str(len(picked)) + '\n')
    print(payload)
    return 0


if __name__ == '__main__':
    sys.exit({'generate': generate, 'record': record, 'finish': finish,
              'released': released}[sys.argv[1]]())
