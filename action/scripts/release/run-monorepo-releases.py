#!/usr/bin/env python3
"""Generate a local composite that releases every component of a monorepo.

A matrix cannot share a moving checkout. A generated composite can, while still
using the action's runtime setup, credentials cleanup, publishing and verification.

The composite moves the release branch once (homeboy#20998): it provisions every
planned component, lets `homeboy release --single-push` push one release commit
with every component's tag, then finishes each component at its tag with `release-head`.
When the installed Homeboy has no --single-push, the same per-component steps
release and push one component at a time.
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


MISSING = 'missing'


def release_asset_count(tag):
    """Asset count of tag's GitHub Release, MISSING without one, None when unknown."""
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
        return MISSING if 'HTTP 404' in found.stderr else None
    try:
        return int(found.stdout.strip())
    except ValueError:
        return None


def incomplete_release(identity):
    """The newest tag when its GitHub Release is unfinished, else None.

    Commits and tags are pushed before packaging, so a component that failed
    after the push has a tag without a GitHub Release. The release before it had
    one, or its only tag is on a Homeboy release commit; hand-made tags and
    components that never create GitHub Releases are left alone.

    A transient GitHub error mid-upload can leave a published release with no
    assets (homeboy#20725). The tag exists, so the component looks unchanged and
    would be skipped forever while release-sourced deploys refuse the release.
    Only a release whose predecessor did carry assets counts, so components that
    never publish assets are left alone. Unknown API state never triggers a repair.
    """
    tags = release_tags(identity)
    if not tags:
        return None
    newest = release_asset_count(tags[0])
    if newest not in (0, MISSING):
        return None
    if len(tags) < 2:
        return tags[0] if newest == MISSING and is_release_commit(tags[0]) else None
    previous = release_asset_count(tags[1])
    if previous in (None, MISSING):
        return None
    return tags[0] if newest == MISSING or previous > 0 else None


def is_release_commit(tag):
    subject = subprocess.run(['git', 'log', '-1', '--format=%s', f'refs/tags/{tag}'],
                             capture_output=True, text=True).stdout
    return subject.startswith(('release:', 'release('))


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


SCRIPT = 'python3 .homeboy-action/scripts/release/run-monorepo-releases.py'
STATE = Path('.homeboy-monorepo')


def head_sha():
    """The checkout's HEAD commit, or '' when there is none."""
    found = subprocess.run(['git', 'rev-parse', '--verify', '--quiet', 'HEAD'],
                           capture_output=True, text=True)
    return found.stdout.strip() if found.returncode == 0 else ''


def load_inputs():
    inputs = json.loads(os.environ['RELEASE_INPUTS'])
    if inputs['components'] != 'all' or inputs.get('component'):
        raise ValueError('Use components: all without a component override')
    return inputs


def action_inputs_for(inputs, row):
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
    # Composite inputs are strings, including booleans from workflow_call.
    return {k: str(v).lower() if isinstance(v, bool) else v
            for k, v in action_inputs.items()}


def prepare_steps(inputs, planned):
    """Provision every planned component, then push all their releases at once."""
    out = []
    env = {'COMPONENT_INDEXES': ' '.join(str(index) for index, _ in planned),
           'GH_TOKEN': '${{ env.MONOREPO_APP_TOKEN }}',
           'RELEASE_BRANCH': inputs.get('release-branch', ''),
           'RELEASE_SKIP_PUBLISH': str(inputs.get('release-skip-publish', '')).lower(),
           'RELEASE_SKIP_GITHUB_RELEASE':
               str(inputs.get('release-skip-github-release', '')).lower(),
           'EXTRA_ARGS': inputs.get('args', ''),
           'HOMEBOY_ACTION_EXECUTION_TIMEOUT_SECONDS':
               str(inputs.get('execution-timeout-seconds', '')),
           'HOMEBOY_ACTION_REQUIRE_CONTAINMENT_PROOF': 'true'}
    for index, row in planned:
        # Planning reads extension manifests and runs their prepare scripts. The
        # component's own step reuses this provisioning, so the inputs match.
        setup = action_inputs_for(inputs, row)
        setup.update({'commands': 'none', 'extension-setup': 'always'})
        for key in ('ssh-key', 'ssh-known-hosts', 'ssh-require-known-hosts', 'npm-token'):
            del setup[key]
        out.append({'id': f'setup_{index}', 'uses': './.homeboy-action',
                    'continue-on-error': True, 'with': setup})
        env[f'SETUP_{index}'] = '${{ steps.setup_%d.outcome }}' % index
    out.append({'id': 'prepare', 'name': 'Push the release commit and all tags together',
                'if': '${{ !cancelled() }}', 'continue-on-error': True,
                'shell': 'bash', 'env': env, 'run': SCRIPT + ' prepare'})
    return out


def release_steps(inputs, index, row, branch, repair_tag=None, prepared=False):
    """Steps that release one component and record its result.

    With prepared, the outputs of the prepare step decide: tag_N finishes the
    pushed tag, run_N=false means the result is already recorded, and neither
    releases the component on its own.
    """
    step_id = f'component_{index}'
    action_inputs = action_inputs_for(inputs, row)
    if repair_tag:
        action_inputs['release-head'] = 'true'
    out = []
    if prepared:
        tag = f'steps.prepare.outputs.tag_{index}'
        pending = f"!cancelled() && steps.prepare.outputs.run_{index} != 'false'"
        action_inputs['release-head'] = '${{ %s != \'\' }}' % tag
        out.append({'id': f'checkout_{index}', 'name': f'Check out the {row["component"]} release',
                    'shell': 'bash', 'continue-on-error': True,
                    'if': "${{ !cancelled() && %s != '' }}" % tag,
                    'env': {'RELEASE_TAG': '${{ %s }}' % tag},
                    'run': 'git checkout --quiet --detach "refs/tags/${RELEASE_TAG}"'})
    if repair_tag:
        out.append({'name': f'Check out {repair_tag} to finish it', 'shell': 'bash',
                    'if': '${{ !cancelled() }}',
                    'run': f'git checkout --quiet --detach "refs/tags/{repair_tag}"'})
    release = {'id': step_id, 'uses': './.homeboy-action',
               'continue-on-error': True, 'with': action_inputs}
    if prepared:
        # A prepare step that died leaves an unknown state: release nothing.
        release['if'] = ("${{ %s && steps.prepare.outcome == 'success' "
                         "&& steps.checkout_%d.outcome != 'failure' }}" % (pending, index))
    out.append(release)
    env = {'COMPONENT_INDEX': str(index), 'COMPONENT_ID': row['component'],
           'OUTCOME': '${{ steps.' + step_id + '.outcome }}'}
    for key in ('released', 'release-version', 'release-tag', 'release-bump-type',
                'skipped-reason'):
        env[key.upper().replace('-', '_')] = '${{ steps.' + step_id + '.outputs.' + key + ' }}'
    if repair_tag:
        env['REPAIRED_TAG'] = repair_tag
    out.append({'name': 'Record ' + row['component'],
                'if': '${{ %s }}' % (pending if prepared else '!cancelled()'),
                'shell': 'bash', 'env': env, 'run': SCRIPT + ' record'})
    if repair_tag or prepared:
        out.append({'name': f'Return to {branch}', 'shell': 'bash',
                    'if': "${{ always() && %s != '' }}" % tag if prepared else '${{ always() }}',
                    'run': f'git checkout --quiet "{branch}"'})
    return out


def planned_steps(inputs, planned, branch):
    """Steps for the planned (index, row) pairs, sharing one push when it helps."""
    prepared = len(planned) > 1 and str(inputs.get('dry-run', False)).lower() != 'true'
    steps = prepare_steps(inputs, planned) if prepared else []
    for index, row in planned:
        steps.extend(release_steps(inputs, index, row, branch, prepared=prepared))
    return steps


def current_branch():
    return subprocess.run(['git', 'rev-parse', '--abbrev-ref', 'HEAD'],
                          capture_output=True, text=True).stdout.strip() or 'HEAD'


def write_composite(directory, name, steps):
    """Write a composite of steps; Actions rejects a composite with none."""
    directory.mkdir(exist_ok=True)
    if not steps:
        steps = [{'name': 'Nothing to release', 'shell': 'bash', 'run': 'true'}]
    action = {'name': name, 'description': 'Release tracked components',
              'runs': {'using': 'composite', 'steps': steps}}
    # JSON is YAML, without a third-party serialization dependency.
    (directory / 'action.yml').write_text(json.dumps(action, indent=2))


def generate():
    inputs = load_inputs()
    directory = STATE
    directory.mkdir(exist_ok=True)
    rows = discover()
    (directory / 'components.json').write_text(json.dumps(rows))
    pending = []
    repairs = []
    planned = head_sha()
    branch = current_branch()
    for index, row in enumerate(rows):
        if unchanged_since_release(row):
            repair_tag = incomplete_release(row['component'])
            if repair_tag:
                print(f'{row["component"]}: release {repair_tag} has no assets; finishing it '
                      'at its tag after the other components', file=sys.stderr)
                repairs.append((index, row, repair_tag))
                continue
            # evaluated_at: the content this "nothing to release" answer is for.
            write_result(index, False, {
                'component': row['component'], 'released': False, 'version': '', 'tag': '',
                'bump': '', 'skipped_reason': 'no-releasable-commits'}, planned)
            continue
        pending.append((index, row))
    steps = planned_steps(inputs, pending, branch)
    # Repairs move the shared checkout to an old tag, so they run last.
    for index, row, repair_tag in repairs:
        steps.extend(release_steps(inputs, index, row, repair_tag=repair_tag, branch=branch))
    write_composite(directory, 'Monorepo releases', steps)


def unreleased_changes(row, evaluated_at):
    """Commits under row's path in HEAD that its recorded answer never saw.

    `homeboy release` fast-forwards the shared checkout to the branch tip, so a
    commit that lands mid-run is released for the components released after it,
    but not for components that were planned out (or ran) before it
    (homeboy#20795). Those commits are in HEAD,
    after the content the component was evaluated at, and after its last tag.
    """
    if not evaluated_at or not head_sha():
        return []
    command = ['git', 'log', '--format=%H', 'HEAD', '^' + evaluated_at]
    tag = last_tag(row['component'])
    if tag:
        command.append('^refs/tags/' + tag)
    found = subprocess.run(command + ['--', row['path']], capture_output=True, text=True)
    if found.returncode != 0:
        # An unanswerable question never reads as "consistent".
        return ['unknown']
    return found.stdout.split()


def latest_results():
    """(index, row, item) for the newest recorded attempt of each component."""
    rows = json.loads((STATE / 'components.json').read_text())
    latest = {}
    for index, row in enumerate(rows):
        path = STATE / f'result-{index}.json'
        item = json.loads(path.read_text()) if path.exists() else None
        latest[row['component']] = (index, row, item)
    return rows, latest


def catch_up():
    """Release, at the moved tip, components changed by commits that landed mid-run.

    Runs after the planned composite. The checkout HEAD is now the content the
    planned steps released, so any component with unreleased changes from a
    mid-run commit gets a step here. A component that already released in the
    planned pass gets a new attempt row; otherwise its planned answer is replaced.
    """
    inputs = load_inputs()
    rows, latest = latest_results()
    pending = []
    for index, row, item in latest.values():
        if item is None or item['failed']:
            continue
        drift = unreleased_changes(row, item.get('evaluated_at', ''))
        if not drift:
            continue
        print(f'{row["component"]}: {len(drift)} commit(s) landed mid-run; releasing at the '
              'moved tip', file=sys.stderr)
        if item['result'].get('released'):
            index = len(rows)
            rows.append(dict(row))
        pending.append((index, row))
    (STATE / 'components.json').write_text(json.dumps(rows))
    write_composite(Path('.homeboy-monorepo-catch-up'), 'Monorepo catch-up releases',
                    planned_steps(inputs, pending, current_branch()))


def prepare():
    """Release the planned components with one push and hand the rest to their steps.

    Writes `tag_N` for each pushed component and `run_N=false` for each one whose
    result is final. Without outputs, every component step releases on its own.
    """
    rows = json.loads((STATE / 'components.json').read_text())
    outputs = []

    def settle(index, reason, failed):
        write_result(index, failed, {
            'component': rows[index]['component'], 'released': False, 'version': '',
            'tag': '', 'bump': '', 'skipped_reason': reason}, head_sha())
        outputs.append(f'run_{index}=false')

    ready = []
    for index in map(int, os.environ['COMPONENT_INDEXES'].split()):
        if os.environ.get(f'SETUP_{index}') == 'success':
            ready.append(index)
        else:
            print(f'::error::{rows[index]["component"]}: setup failed; not released')
            settle(index, 'release-failed', True)

    batch_file = STATE.resolve() / 'single-push.json'
    batch_file.unlink(missing_ok=True)
    exit_code, batch = 0, None
    if ready:
        exit_code = subprocess.run(
            ['bash', str(Path(__file__).with_name('run-release-with-liveness.sh'))],
            env=dict(os.environ, RELEASE_SINGLE_PUSH_OUTPUT=str(batch_file),
                     RELEASE_SINGLE_PUSH_PATHS='\n'.join(rows[i]['path'] for i in ready))
        ).returncode
        if batch_file.exists() and batch_file.stat().st_size:
            batch = json.loads(batch_file.read_text())
    items = ((((batch or {}).get('data') or {}).get('result')) or {}).get('results')
    if items is not None:
        head = head_sha()
        for index, item in zip(ready, items, strict=True):
            result = item.get('result') or {}
            if item['status'] == 'pushed':
                (STATE / f'prepared-{index}.json').write_text(json.dumps({
                    'evaluated_at': head, 'version': result['new_version'],
                    'tag': result['tag'], 'bump': result['bump_type']}))
                outputs.append(f'tag_{index}={result["tag"]}')
            elif result.get('skipped_reason'):
                settle(index, result['skipped_reason'], False)
            else:
                print(f'::error::{rows[index]["component"]}: release preparation failed: '
                      f'{item.get("error") or "see the release log"}')
                settle(index, 'release-failed', True)
    elif batch is not None:
        # A refused batch has prepared and pushed nothing.
        print('::warning::Homeboy refused the shared push; releasing one component per push')
    elif exit_code != 0:
        print('::error::Preparing the releases ended without a result')
        for index in ready:
            settle(index, 'release-failed', True)
    with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
        output.writelines(line + '\n' for line in outputs)
    return 0


def write_result(index, failed, result, evaluated_at):
    (STATE / f'result-{index}.json').write_text(json.dumps(
        {'failed': failed, 'evaluated_at': evaluated_at, 'result': result}))


def record():
    failed = os.environ['OUTCOME'] != 'success'
    result = {'component': os.environ['COMPONENT_ID'],
              'released': not failed and os.environ.get('RELEASED') == 'true',
              'version': os.environ.get('RELEASE_VERSION', ''),
              'tag': os.environ.get('RELEASE_TAG', ''),
              'bump': os.environ.get('RELEASE_BUMP_TYPE', ''),
              'skipped_reason': ('release-failed' if failed else
                                 os.environ.get('SKIPPED_REASON', ''))}
    # The step may have fast-forwarded; its answer covers HEAD as it is now.
    evaluated_at = head_sha()
    prepared_file = STATE / f"prepared-{os.environ['COMPONENT_INDEX']}.json"
    if prepared_file.exists():
        # The step only finished a pushed tag; the shared push decided the version.
        prepared = json.loads(prepared_file.read_text())
        evaluated_at = prepared.pop('evaluated_at')
        result.update(prepared)
    if os.environ.get('REPAIRED_TAG'):
        result['repaired'] = True
        result['tag'] = result['tag'] or os.environ['REPAIRED_TAG']
    write_result(os.environ['COMPONENT_INDEX'], failed, result, evaluated_at)


def finish():
    rows, latest = latest_results()
    newest = {index for index, _, _ in latest.values()}
    results, failed = [], False
    for index, row in enumerate(rows):
        path = STATE / f'result-{index}.json'
        item = json.loads(path.read_text()) if path.exists() else {
            'failed': True, 'result': {'component': row['component'], 'released': False,
                                     'version': '', 'tag': '', 'bump': '',
                                     'skipped_reason': 'result-missing'}}
        if index in newest and not item['failed']:
            drift = unreleased_changes(row, item.get('evaluated_at', ''))
            if drift:
                # Other components shipped content this one never released:
                # a success here would let a deploy pair them (homeboy#20795).
                print(f'::error::{row["component"]} has unreleased changes from commits that '
                      f'landed mid-run: {", ".join(c[:12] for c in drift)}', file=sys.stderr)
                item['failed'] = True
                item['result']['unreleased_commits'] = drift
                if not item['result'].get('released'):
                    item['result']['skipped_reason'] = 'changed-mid-run'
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
    sys.exit({'generate': generate, 'catch-up': catch_up,
              'prepare': prepare, 'record': record, 'finish': finish,
              'released': released}[sys.argv[1]]())
