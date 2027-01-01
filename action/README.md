# Homeboy Action

> **Developed in [Extra-Chill/homeboy](https://github.com/Extra-Chill/homeboy/tree/main/action).** This repository is the published copy: each release lands here as one commit tagged `vX.Y.Z`, and `v2` moves to it once the consumer contract passes. Open issues and pull requests against `Extra-Chill/homeboy`.

GitHub Action for running [Homeboy](https://github.com/Extra-Chill/homeboy) review, bench, and release commands in CI.

Works with **any Homeboy extension** — WordPress, Rust, Node, or your own custom extension.

## Action Channel

Use the floating `v2` channel for normal GitHub Actions workflows:

```yaml
- uses: Extra-Chill/homeboy-action@v2
```

The action release stream is aligned with that channel. Release commits and tags use `v2.x.y`, and the floating `v2` tag moves to the latest compatible `v2.x.y` release.

## Breaking Change Notice

The generic source-mutation interface has been removed: `autofix`, `autofix-mode`, `autofix-open-pr`, `autofix-max-commits`, `autofix-commands`, and `autofix-label` are no longer accepted by the action or reusable workflow. Quality runs are read-only; lint, test, review reporting, failure digests, and final status enforcement remain available.

Code audit, `refactor`, and categorized issue reconciliation have also been removed, following their deletion from Homeboy ([Extra-Chill/homeboy#15774](https://github.com/Extra-Chill/homeboy/issues/15774)). `review audit`, `review audit-baseline`, and `refactor` are no longer recognized commands, and the `auto-issue` and `expected-commands` inputs are gone. Reusable-workflow callers must stop passing those inputs; lint autofix is a local command, `homeboy review lint <component> --fix`.

## Quick Start

### PR Quality Checks

Prefer the reusable workflow so Homeboy Action owns the CI DAG and result
aggregation. It projects binary setup, command execution, artifact
publication, result reconciliation, and enforcement into named GitHub jobs and
steps. A failed command appears as `Run candidate Lint` or
`Run candidate Test` in the GitHub UI and `gh run view --log`, rather than
as an anonymous composite-action step. The workflow runs all requested quality
commands before failing, so a lint failure does not hide test
feedback.

For pull requests with `differential-gating: 'true'`, the reusable workflow
materializes one candidate Homeboy binary, then runs candidate and base phases
in separate jobs. The final reconciliation check owns differential attribution:
it accepts only artifacts bound to the repository, candidate SHA, base SHA,
command, component, action revision, CLI revision, and phase identity. Missing
or mismatched evidence fails closed. A candidate timeout or execution error
fails the candidate job after evidence upload; comparable findings still defer
to the differential verdict. Direct composite-action callers keep the combined
behavior.

Failed PR reconciliation prints an exact `homeboy review ci triage` command
and, when evidence is available, an exact `homeboy runs import --from-gh-actions`
command for the selected artifact, including on reruns that reuse an earlier
attempt's artifact. The job summary and enabled PR comment link back to the
failed job.

For unsharded changed-scope Rust Test failures with valid per-test sidecars,
the baseline enumerates the base inventory without executing it, then replays
only the candidate's failed identities that exist at base via a base-bound
`HOMEBOY_TEST_SHARD_MANIFEST`. Normal runner-owned outcome/inventory sidecars
still drive reconciliation; candidate-only test failures remain introduced.
Full-scope candidates, unsupported runners, and missing selection evidence
retain the full baseline. An empty base intersection fails closed rather than
silently running the whole suite. Compilation/enumeration costs still apply.

Before that reconciliation blames the PR for a test failure that appears only
on the candidate, `retry-introduced-test-failures: 'true'` (the default) gives
it a chance to prove that failure flaky: it checks out the candidate SHA a
second time and retries each candidate-only test identity alone, up to
`retry-introduced-test-attempts` (default `2`) times. A test that passes
within its retry budget is reported `flaky` in a `::warning::` and excluded
from the verdict; a test that fails every attempt stays `introduced` and is
named in the `::error::` that blocks the PR. This currently retries the
`cargo-nextest` and `cargo test` runners only — Homeboy has no CLI flag to
re-run a specific set of test identities, so the retry drives the runner
directly. Any other runner is announced as unsupported and falls back to
today's behavior of blaming the PR outright. See
[Extra-Chill/homeboy#14984](https://github.com/Extra-Chill/homeboy/issues/14984).

Set `test-build-command` (for example, `cargo nextest run --workspace --no-run`)
when the Test build also produces the Homeboy binary. `Candidate Test` runs that
command from the candidate checkout root, then uses `test-build-binary-path`
(default `target/debug/homeboy`, relative to the checkout or absolute) instead
of waiting for the prepared binary. For Cargo source builds, `Candidate Test`
restores the same source cache as Prepare before running the command, but
never saves to it. With no source build, no hit, or a failed restore, the
command runs as usual. The build and Test phase share the checkout's `target`
directory and `NEXTEST_PROFILE`; use matching build flags and profile to
reuse the built tests. Other commands and PR policy still use the prepared
binary. Leave the command empty to keep the existing path.
This option cannot be combined with `test-shards` above `1`,
`differential-gating: 'true'`, or `components`.

Set `test-shards` above `1` to use the generic Homeboy test inventory contract.
The candidate Test command is then invoked with `HOMEBOY_TEST_INVENTORY_ONLY=1`;
the selected extension writes `homeboy-test-inventory.json` with schema
`homeboy/test-inventory/v1`, stable test IDs, and optional `duration_ms` values.
Each shard receives a digest-bound `HOMEBOY_TEST_SHARD_MANIFEST`. Default and
empty `test-shards` values retain the established unsharded Test path.

Changed-scope resolution can map a tiny diff onto a huge test-file selection.
Set `max-changed-test-files` to a positive integer to define the largest
changed-scope Test selection permitted in one process. The reusable workflow
`homeboy/test-inventory/v1` contains generic test IDs, not selected file counts
or a test-to-file mapping. `max-changed-test-files` therefore remains enforced
only by Homeboy's changed-file selection contract; sharding never reinterprets
inventory entry count as files. Complete per-test `duration_ms` inventory
evidence enables a post-plan budget check against `test-timeout-seconds`; the
shipped durationless inventory contract reports budget fit as unknown. A shard
count above available inventory tests is reduced to the available count.

```yaml
name: CI
on: [pull_request]

concurrency:
  group: ci-${{ github.event.pull_request.number || github.ref }}
  cancel-in-progress: true

jobs:
  homeboy:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      extension: wordpress
      commands: review lint,review test
      php-version: '8.3'
    secrets: inherit
```

### Monorepo CI

Select only PR/push-touched components without a consumer-owned detect job:

```yaml
name: CI
on: [pull_request, push]
permissions: {contents: write, pull-requests: write, issues: write}
jobs:
  homeboy:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      components: changed
      shared-paths: '.github/**'
    secrets: inherit
```

Require the stable `homeboy / Components` check in branch protection. Empty
matrices pass; detection errors or any component failure fail that check.
`shared-paths` accepts newline-separated globs. Detection uses the PR base/head
SHAs or push before/SHA (including initial pushes), with Homeboy v0.565.9.
Changed mode also selects same-repo dependents. Set
`pull-request-direct-only: true` (default `false`) to test only directly changed
components on pull requests; pushes and merge groups still include dependents,
and a `shared-paths` match still selects every component.
Use `components: all` for nightly/dispatch runs; it discovers tracked and
unignored `homeboy.json` files, including the root. Changed mode needs a PR or
push range. Each selected directory resolves its own component ID, extensions,
and PHP/Node toolchain and runs the action's candidate/baseline differential
path. With `differential-gating: 'true'`, pushes use the commit before the push
as that baseline, so a push to main fails only for failures it introduced.
Nested boundaries and scope excludes are honored by Homeboy.

Omit `components` to retain the existing root/`component` workflow. Monorepo
mode runs unsharded per-component CI (`test-shards` is not used); it does not
run PR merge policies. Keep PR merging in a separate job gated on Components.

### Monorepo releases

Call `release.yml` once per merge instead of using a component matrix:

```yaml
jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      components: all
    secrets: inherit
```

Grant the release workflow's existing write permissions. Every tracked
`homeboy.json` (including the root) is discovered in sorted path order. Each
component resolves its own toolchain and gets its own `<id>-vX.Y.Z` tag
(`vX.Y.Z` for the root), artifacts and GitHub Release.

A run adds one release commit to the release branch (default `main`) for its
planned components, so a merge queue is rebuilt once instead of once per
component:

1. Every planned component is provisioned, then
   `homeboy release <paths> --single-push` bumps each component locally and
   puts all version bumps and changelog entries in one commit, such as
   `release: events v0.191.0, users v0.97.0`. Every released component's tag
   points at it. A component that fails here leaves no change or tag, and the
   others still ship.
2. The commit and tags go out in one atomic push. If the branch moved first,
   they are recreated on the new tip and pushed again, a bounded number of times.
3. Each component is packaged, published and verified at its tag
   (`release-head`), one after another. A failure here is reported as
   `release-failed` with the pushed tag.

Provisioning of all components happens before step 1, so components that need
different PHP or Node versions are planned with the last one installed; each is
packaged with its own. A run with one planned component, a dry run, and a
Homeboy version without `--single-push` use one full release (own commit and
push) per component instead. So does a shared push that Homeboy refuses before preparing
anything, with a warning in the log.

The starting source SHA is checked for staleness once. No releasable commits is a
successful skip. Failures do not stop other components, but fail the job at the
end. Release-commit pushes are not filtered in this mode, allowing a later run to
catch up missed releases. A component whose newest tag has no GitHub Release (it
failed after the push), or a GitHub Release without assets while the release
before it had some (for example after a transient GitHub error mid-upload), is
finished at its tag with `release-head` after the other components, and reported
with `repaired: true`. Components that never create GitHub Releases are left alone.
Releasing syncs to the branch tip, so a commit that lands mid-run can ship in
some components before others see it. After the planned components, a catch-up
pass releases, at that same tip, every component the mid-run commits touched. It
adds a push only when there are such commits. If any component still has changes from mid-run commits that were never
released, it is reported with `skipped_reason: changed-mid-run` and
`unreleased_commits`, and the job fails. A deploy gated on success never pairs a
half-released change.

`release-results` is a JSON list of
`{component, released, version, tag, bump, skipped_reason}`. The same JSON is
uploaded as `homeboy-monorepo-releases`, including on component failure.
Single-component outputs remain specific to single-component mode. Post-release
dispatch works in both modes: with `dispatch-repo` set, `components: all` sends
one `repository_dispatch` per component released in that run (see below).
`dry-run` and publish opt-outs apply to every component. Do not combine
`components: all` with `component`. Omit `components` to keep the existing
single-component workflow unchanged.

### Reusable Workflow Permissions

The reusable workflow requests `contents: write`, `pull-requests: write`, and
`issues: write`. Its caller must grant those permissions because GitHub rejects
a called workflow that asks for a scope the caller did not grant before it
schedules any jobs. The canonical minimal caller is maintained in
[`fixtures/reusable-workflow-minimal-consumer.yml`](fixtures/reusable-workflow-minimal-consumer.yml)
and is release-gated against `ci.yml`.

### Named-Phase Migration

Existing direct action calls remain supported and preserve the combined
composite lifecycle:

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: wordpress
    commands: review lint,review test
```

Move CI quality gates to the reusable workflow when GitHub-native failure
attribution is required. Replace the action step with a job-level `uses` call,
move its `with` values under the job, and add `secrets: inherit` when the
action needs repository credentials. Keep direct action calls for release,
operations, and other cases that require the composite action in an existing
job. The reusable workflow retains structured result artifacts, failure
digests, phase timings, and final status enforcement.

```yaml
jobs:
  quality:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      extension: wordpress
      commands: review lint,review test
    secrets: inherit
```


When validating Homeboy itself or another project that needs to build a binary
before running quality checks, keep the build as the hard gate and let the
reusable workflow run all quality commands after the binary is available:

```yaml
jobs:
  homeboy:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      component: homeboy
      commands: review lint,review test
      build-command: cargo build --release
      build-artifact-path: target/release/homeboy
    secrets: inherit
```

### Scheduled dependency refresh

Consumers can pick up upstream releases even when they have no new commits:

```yaml
name: Dependency refresh
on:
  schedule:
    - cron: '17 6 * * *'
  workflow_dispatch:
permissions:
  contents: write
  issues: write
  pull-requests: write
jobs:
  refresh:
    uses: Extra-Chill/homeboy-action/.github/workflows/deps-refresh.yml@v2
    secrets: inherit
```

Declare `dependency_stack` in `homeboy.json` (Homeboy v0.431.0+). The workflow
uses the same Homeboy installation and `HOMEBOY_APP_ID` / `HOMEBOY_APP_PRIVATE_KEY`
token pattern as `release.yml`, with `github.token` as fallback. Install the App
on the consumer with contents and pull-request write access: App-created PRs do
not require the organization’s “Actions can create PRs” setting. Without App
credentials, PR creation remains subject to that setting and token permissions.

No outdated edges means no action. Each updated edge routes on its own. When
`release.refresh_dependencies` is `true`, non-breaking edges are released
directly through `release.yml`, retaining its failure-marker and release
checks. Breaking edges (including unknown breaking verdicts), or every edge for
consumers not opted into automatic releases, are refreshed on top of the
post-release default branch and opened/updated as `homeboy/deps-refresh`, so a
breaking upstream only holds itself back. The PR job runs the same
`review lint,review test` action entry point as reusable CI, lists versions and
breaking reasons in the PR, and reports gate failures in both the PR and run.
Failed/unresolvable edges fail closed rather than triggering a release.

The workflow owns the `release` concurrency group (`cancel-in-progress: false`),
matching the normal release caller above. **Do not add that group to the refresh
caller itself**: the nested workflow already holds it. Scheduled callers should
run from the default/release branch. Optional inputs are `action-ref` (default
`v2`) and `publisher-known-hosts` (forwarded to release for SSH publishers).
Release publishing secrets are inherited, just as with `release.yml`.

### Continuous Release

Fully automated releases — no human input needed. Triggers on every push to main, checks for releasable conventional commits since the last tag, computes the version, generates changelog, bumps version targets, tags, creates a GitHub Release, and publishes.

Prefer the reusable release workflow so Homeboy Action owns the whole pipeline. The caller is ~15 lines:

```yaml
name: Release
on:
  push:
    branches: [main]
  workflow_dispatch:
    inputs:
      dry-run:
        description: 'Preview the release without making changes'
        type: boolean
        default: false

concurrency:
  group: release
  cancel-in-progress: false

jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      dry-run: ${{ inputs.dry-run || false }}
      args: '--setting database_type=mysql'   # optional, passed through
    secrets: inherit
```

The caller must grant `contents: write`, `issues: write`, `pull-requests: write`,
and `id-token: write` — GitHub fails a called workflow that requests a scope
the caller did not grant before it schedules any jobs. The canonical minimal
caller is maintained in
[`fixtures/reusable-release-minimal-consumer.yml`](fixtures/reusable-release-minimal-consumer.yml).

Available inputs: `dry-run`, `args`, `extension`, `extension-ref`, `component`,
`prepared-ref`, `release-exact`,
`php-version`, `node-version`, `release-skip-publish`,
`release-skip-github-release`, `release-branch`, `execution-timeout-seconds`,
`publisher-known-hosts`, `dispatch-repo`, `dispatch-event`.
`args` is appended to both the dry-run check and the real `homeboy release`
invocation, so they agree. For example, a manual dispatch with
`args: --bump minor --force-lower-bump` overrides a blocked bump policy.
Workflow outputs mirror the composite action (`released`, `release-version`,
`release-tag`, `release-bump-type`, `skipped-reason`, `tooling-identity`) so a
post-release job can chain on the result. The workflow also exposes
`source-sha` and `released-source-sha` for prepared-source consumers.

Publisher SSH credentials are optional. Map an existing consumer secret to the
declared reusable-workflow secret and provide pinned host keys as a workflow
input; the private key is loaded into an agent only for the real release and is
removed before the action finishes:

```yaml
jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      publisher-known-hosts: |
        publish.example.com ssh-ed25519 AAAA...pinned-host-key...
    secrets:
      PUBLISH_SSH_KEY: ${{ secrets.EXISTING_PUBLISHER_SSH_KEY }}
```

Do not use `ssh-keyscan` output for `publisher-known-hosts`. The dispatch
payload's `sha` and `released-source-sha` identify the source repository commit;
any publisher or mirror commit is a separate downstream identity.

#### npm publishing credentials

The release action prefers npm trusted publishing through GitHub OIDC. Grant
`id-token: write`, configure the npm package's trusted publisher, and omit
`NPM_TOKEN`. For registries or packages that do not support trusted publishing,
map an existing token to the reusable workflow's declared `NPM_TOKEN` secret.
The token is passed as `npm-token` only to the real release step and is never
passed to a dry run or emitted as an output.

```yaml
name: Release
on:
  push:
    branches: [main]
  workflow_dispatch:
    inputs:
      dry-run:
        type: boolean
        default: false

permissions:
  contents: write
  issues: write
  pull-requests: write
  id-token: write

jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      dry-run: ${{ inputs.dry-run || false }}
    secrets:
      NPM_TOKEN: ${{ secrets.NPM_TOKEN }}
```

The `NPM_TOKEN` mapping may be omitted entirely for OIDC-only consumers. A
dry-run never receives the token and never publishes.

#### Release credentials

Set `HOMEBOY_APP_ID` and `HOMEBOY_APP_PRIVATE_KEY` as repository secrets to
release with a GitHub App token (enables workflow re-triggers). Both are optional: without them the workflow falls back to the
automatic `GITHUB_TOKEN`, which is sufficient for tag and GitHub Release
creation in the same repository. Pass `secrets: inherit` from the caller.

#### Failed-release retry protection

A failed release records its SHA in an Actions cache keyed by
`release-last-failed-<branch>-<source-sha>-<component>-<tooling-identity>`.
Unattended pushes of the same source SHA, component, and resolved tooling are
then skipped — without this,
every push retriggers a doomed release in a loop. Because the key includes the
resolved tooling identity, a fixed homeboy binary or extension revision
produces a fresh key and a previously-blocked SHA self-heals
(homeboy-action#257). Dispatching the caller workflow manually always
bypasses the marker: a human dispatch is an explicit "retry this now". Pushes
whose head commit is itself a `release:` commit skip the pipeline entirely.

For dependency-preparation jobs, `prepared-ref` selects the source to release.
The check job resolves it to an immutable SHA, requires it to equal the current
`release-branch` tip, and checks out that same SHA for the real release. This
validation is repeated in the real release job immediately before the action
starts, preventing a stale prepared commit from releasing over newer branch
state. If the branch advances during preparation, the run now succeeds as a
skip, writes a notice and job-summary reason naming the newer SHA, and leaves
the next run to release it. A release execution failure also writes the step,
command, exit code, and last 40 log lines to the job summary. Pass a branch such
as `prepared-ref: main` when sequential monorepo jobs need the newest branch tip
after an earlier component release commit; the
workflow resolves that branch again and exposes `source-sha` plus
`released-source-sha` for downstream callers. Empty `component` and
`prepared-ref` preserve root-consumer behavior.

Set `release-exact: true` when the branch moves faster than a release run. The
run then releases `prepared-ref` itself even if the branch has moved past it:
the tag holds only the prepared source, the branch receives the release through
a merge commit, and newer commits wait for the next run. This needs a Homeboy
with `homeboy release --exact`.

Inside a reusable workflow `uses: ./` would resolve to the caller's checkout,
so the workflow pins `Extra-Chill/homeboy-action` via an `action-ref` input
(default `v2`) resolved to one immutable revision per run — the same contract
as the reusable CI workflow.

#### Post-release dispatch

Set `dispatch-repo` to have the workflow send a `repository_dispatch` to
another repository after a real, successful release — for example a central
deploy workflow that receives every component's releases. A dry run never
dispatches. A dispatch failure fails only the `dispatch` job; the release is
already tagged and published and is not rolled back.

```yaml
jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      dispatch-repo: my-org/my-deploy-repo
      dispatch-event: component-released   # default
    secrets: inherit
```

The receiving workflow declares `on: repository_dispatch: types: [component-released]`
and reads `github.event.client_payload`:

```json
{
  "component": "my-plugin",
  "repository": "my-org/my-plugin",
  "version": "1.2.3",
  "tag": "v1.2.3",
  "bump": "minor",
  "sha": "0123456789abcdef0123456789abcdef01234567",
  "run_url": "https://github.com/my-org/my-plugin/actions/runs/123"
}
```

`component` is the Homeboy portable id from `homeboy.json`, not the repository
name. The dispatch `sha` is the peeled commit SHA of the emitted tag, so it
identifies the actual released source even when `prepared-ref` differs from the
triggering event SHA.

`GITHUB_TOKEN` cannot dispatch to another repository. The job uses
`secrets.DISPATCH_TOKEN` when the caller provides one (a token with
`contents: write` on the target), otherwise a `HOMEBOY_APP_*` installation
token scoped to exactly `dispatch-repo` — so the Homeboy App must be installed
on the target repository. With neither, the job fails with an explicit error.
Outputs `dispatched` and `dispatch-repo` are exported for chaining.

In `components: all` mode the same job sends one event per component that the
run actually released, with the same payload and token. `component`, `version`,
`tag` and `bump` describe that component (nested components use
`<id>-vX.Y.Z` tags); components with nothing to release send nothing, and a
component failure does not suppress events for the components that did
release. A dry run, or a run that releases nothing, sends no events. If any
event fails, the remaining ones are still sent and the `dispatch` job fails.

```yaml
jobs:
  release:
    uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2
    with:
      components: all
      dispatch-repo: my-org/my-deploy-repo
    secrets: inherit
```

#### Direct composite action

Components that need the release inside a larger job can still call the action directly:

```yaml
name: Release
on:
  push:
    branches: [main]
  workflow_dispatch:

concurrency:
  group: release
  cancel-in-progress: false

jobs:
  release:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          token: ${{ secrets.GITHUB_TOKEN }}

      - uses: Extra-Chill/homeboy-action@v2
        id: release
        with:
          extension: rust
          component: my-project
          commands: release
```

The release command:

1. Scans conventional commits since the last version tag
2. Computes version bump: `feat:` → minor, `BREAKING CHANGE` → major, and
   **everything else → patch**. `fix:` is patch, but so are `chore:`, `ci:`,
   `docs:`, `test:` and any commit with no conventional prefix at all: Homeboy
   classifies them as `other`, which is patch-level
   (`homeboy` `crates/homeboy-release/src/release/planning_semver.rs`). A
   commit range containing only `ci:` commits therefore produces a patch
   release, not a skip
3. Skips only when Homeboy predicts no version at all — the `check` job runs a
   release dry run and treats an empty predicted version as "nothing to
   release". In practice that means an already-released HEAD (for example the
   `release:` commit the workflow itself pushes), not a particular commit type
4. Generates changelog entries via `homeboy changelog add`
5. Bumps version targets (Cargo.toml, package.json, VERSION, etc.)
6. Finalizes changelog (`[Next]` → `[VERSION] - DATE`)
7. Commits, creates an annotated tag, pushes, and creates a GitHub Release

After the tag push, downstream build jobs can produce artifacts and then call Homeboy Action again with `release-head: 'true'` and `release-from-artifacts: <path>` to publish those artifacts through the native Homeboy release pipeline.

### Benchmarks

Run `homeboy workload run --kind bench` in CI and preserve the raw structured output for downstream review agents:

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: rust
    component: homeboy
    commands: bench
    rig: main,pr
    scenario: cli-startup
    iterations: 10
```

Bench runs write the exact `homeboy workload run --kind bench --output` payload to `$RUNNER_TEMP/homeboy-ci-results/bench.json` (outside the checkout; Homeboy adds only `homeboy.json` to a repository), upload it as a `homeboy-ci-results-<component>-<commands>-<job>-<os>-<runtime>` artifact, and render a compact PR-summary section when PR comments are enabled.

Homeboy Action also runs `homeboy runs export --since 24h --output homeboy-observations` after command execution and uploads the result as a separate `homeboy-observations-<component>-<commands>-<job>-<os>-<runtime>` artifact. This export is best-effort: if the current Homeboy version does not support observation export or no observations exist, the CI result is unchanged.

Set `import-observations: true` on jobs that should consume observation bundles uploaded by earlier jobs in the same workflow run. The action downloads `homeboy-observations-*` artifacts, imports each downloaded bundle with `homeboy runs import <dir>`, and continues cleanly when no matching artifacts exist.

Artifact boundaries:

- `homeboy-ci-results-<component>-<commands>-<job>-<os>-<runtime>`: immediate structured command outputs used for pass/fail decisions and PR rendering, such as `bench.json`. When extension runtime setup times out before review commands run, `setup.json` identifies the blocked extension and command, records cleanup and retry details, and links to the full redacted stdout and stderr in the observation bundle.
- `homeboy-observations-<component>-<commands>-<job>-<os>-<runtime>`: persisted Homeboy run history exported for later import/query by agents and other tooling. The suffix prevents collisions when a workflow splits lint/test across jobs, matrix dimensions, or multiple action invocations.

#### Continuous release outputs

| Output | Description |
|--------|-------------|
| `released` | `true` if a release was created, `false` if skipped |
| `release-version` | Version number (e.g. `0.63.0`) |
| `release-tag` | Git tag (e.g. `v0.63.0`) |
| `release-bump-type` | Bump type used (`patch`, `minor`, `major`) |

Use these outputs to gate downstream jobs:

```yaml
  build:
    needs: release
    if: needs.release.outputs.released == 'true'
    # ... build and publish steps
```

### Required Portable Config (`homeboy.json`)

`homeboy.json` at repository root is required by Homeboy Action.

```json
{
  "id": "my-project",
  "extensions": {
    "wordpress": {}
  }
}
```

## Inputs

| Input | Required | Default | Description |
|-------|----------|---------|-------------|
| `version` | No | `latest` | Homeboy version to install (e.g. `0.52.0`) |
| `source` | No | | Path to build homeboy from source (e.g. `.`). Falls back to release binary. |
| `extension` | No | | Extension ID (e.g. `wordpress`, `rust`, `node`) |
| `extension-source` | No | `Extra-Chill/homeboy` | Git URL to install the extension from. The default uses the Homeboy monorepo's `extensions/` directory. See [legacy extension pins](#legacy-extension-pins) for the two cases that select the frozen repository before installation. |
| `extension-ref` | No | | Git revision to install the extension at. When it is immutable (a commit SHA, or a tag that `git ls-remote` still resolves to the installed commit) and the restored Homeboy cache tree was installed from the same source at the same ref, the cached install is reused instead of reinstalled. Branches and an empty ref always refresh through `homeboy extension refresh`. On supported CLIs, exact-ref deploys keep already installed extensions with that pin rather than replacing them with the CLI release's versions. |
| `commands` | No | `review lint,review test` | Comma-separated commands to run |
| `component` | No | *(repo name)* | Component name (auto-detected from repo) |
| `args` | No | | Extra arguments passed to each command |
| `ssh-key` | No | | SSH private key for `deploy` operations commands. Starts an agent and loads it; if empty, SSH is assumed pre-configured. |
| `ssh-known-hosts` | No | | Extra `known_hosts` entries for the servers those commands reach. |
| `ssh-require-known-hosts` | No | `false` | Require pinned `ssh-known-hosts` and strict host verification; used by the reusable publisher credential handoff. |
| `config-dir` | No | | Repo-relative Homeboy config root (`projects/`, `servers/`, `components/`), exported as `HOMEBOY_CONFIG_ROOT` so operations commands can resolve checked-in targets. See [Deploy from CI](#deploy-from-ci). |
| `rig` | No | | Bench rig pair/list passed to `homeboy workload run --kind bench --rig` |
| `scenario` | No | | Bench workload ID passed to `homeboy workload run --kind bench --workload` |
| `iterations` | No | | Bench iteration count passed to `homeboy workload run --kind bench --setting iterations=N` |
| `differential-gating` | No | `false` | Compare `review lint`/`review test` failures against the PR base, or the commit before a push, and fail only when the candidate is worse. Opt-in. |
| `baseline-commands` | No | `auto` | Commands to rerun at the base commit when `differential-gating` is true. `auto` reruns requested `review lint`/`review test` commands; use a comma-separated subset such as `review test` or `none` to skip baseline reruns. |
| `retry-introduced-test-failures` | No | `true` | Before blaming the PR for a candidate-only test failure, retry it in isolation on the candidate to rule out flakiness. Requires `differential-gating`. Currently supported for the `cargo-nextest` and `cargo test` runners only. |
| `retry-introduced-test-attempts` | No | `2` | Retry attempts per candidate-only test identity when `retry-introduced-test-failures` is true. |

Test reconciliation consumes Homeboy's `homeboy/test-outcomes/v1` and `homeboy/test-inventory/v1` sidecars named `<command-stem>.test-outcomes.json` and `<command-stem>.test-inventory.json`. The inventory carries the complete nonempty selected test-ID set; outcomes carry only the duplicate-free `failed_test_ids` observed by the adapter. When a runner plans coarser units than it reports failures at (WordPress PHPUnit plans test files and reports `Class::method` failures), outcomes also carry `failed_test_units`, mapping each failed ID that is not itself an inventory ID to the inventory unit that contains it; differential attribution still compares the precise failed IDs, while baseline reruns select the units. Both sidecars bind the canonical Test command identity, runner, runner/workspace/execution fingerprints, and a canonical SHA-256 inventory fingerprint; configured suffixes remain part of the output stem and actual invocation. Shard aggregation validates every pair against its immutable manifest, unions exact inventory and observed failure identities, and emits a deterministic aggregate pair. Failed candidate, baseline, and shard Test phases require complete, provenance-matched evidence; unavailable evidence fails closed. This consumer contract is paired with Extra-Chill/homeboy#13371 and a homeboy-extensions adapter follow-up.
| `observation-window` | No | `24h` | Duration window passed to best-effort `homeboy runs export --since` for the separate matrix-safe observations artifact. |
| `execution-timeout-seconds` | No | `1800` | Per-command wall-clock budget. The action writes liveness notices and returns timeout evidence when the budget expires. |
| `test-timeout-seconds` | No | inherited / `1500` | Homeboy test-child budget. Direct action calls preserve `HOMEBOY_TEST_TIMEOUT_SECONDS` when omitted; the reusable workflow defaults to `1500`. Must leave cleanup margin below `execution-timeout-seconds`. |
| `max-changed-test-files` | No | *(unset)* | Existing changed-scope file-selection cap, enforced by Homeboy. Generic Test inventory does not expose the file mapping needed to apply it per shard. |
| `test-build-command` | No | `""` | Build the tests and Homeboy binary in Candidate Test without waiting for the prepared binary. Empty keeps the prepared-binary path. |
| `test-build-binary-path` | No | `target/debug/homeboy` | Checkout-relative or absolute path to the binary produced by `test-build-command`. |
| `test-shards` | No | `1` | Number of deterministic Test shards. Empty and `1` preserve the unsharded path; integers above `1` activate inventory planning and cap preflight. |
| `nextest-profile` | No | `""` | Nextest profile exported as `NEXTEST_PROFILE` to unsharded candidate, baseline, and retry Test phases (for example, a PR profile with a `default-filter`). Empty uses nextest's `default` profile. Use this instead of `-- --profile`: the Rust runner rejects passthrough args under changed-scope selection and shard replay. Shard steps keep `ci`. |
| `allow-oversized-test-scope` | No | `false` | Explicitly allow an opted-in sharded plan with complete duration evidence whose estimated process duration exceeds `test-timeout-seconds`. |
| `cleanup-timeout-seconds` | No | `15` | Process-group teardown budget after a command finishes or times out. The action retains command logs and fails with diagnostics if cleanup cannot finish. |
| `import-observations` | No | `false` | Download and best-effort import earlier `homeboy-observations-*` artifacts from the same workflow run before command execution. |
| `php-version` | No | | PHP version (sets up via `shivammathur/setup-php`) |
| `node-version` | No | | Node.js version (sets up via `actions/setup-node`) |
| `auto-setup` | No | `true` | Install component dependencies with `homeboy component setup`. The package manager comes from the component and its extensions, not the action. Recognized transient registry failures get up to three attempts within the same setup timeout; lockfile and dependency resolution errors fail immediately. Turning this off does not skip extension setup; see `extension-setup`. |
| `extension-setup` | No | `auto` | When to run `homeboy extension setup`. `auto` runs it when quality or release commands are present and skips it for operations-only invocations (`deploy`, `git`), which still install and pin the extension. `always` runs it on every invocation. |
| `scope` | No | `auto` | Execution scope: `auto` uses changed scope on PRs and full scope elsewhere; `changed` forces `--changed-since` when a base SHA is available; `full` scans the full workspace. Operations-only invocations (`deploy`, `git`) skip changed-scope resolution and report full scope. |
| `comment-key` | No | *(auto)* | Shared PR comment key so multiple jobs aggregate into one sticky comment |
| `comment-section-key` | No | *(auto)* | Section key within the shared PR comment |
| `comment-section-title` | No | *(auto)* | Visible heading for this section in the shared PR comment |
| `pr-policy` | No | | Path to a repo-local PR policy file for deterministic PR open/update and auto-merge eligibility |
| `pr-open-policy` | No | | Path to a repo-local PR open/update policy file. Defaults to `pr-policy` when empty. |
| `pr-policy-merge` | No | `false` | Merge the PR when `pr-policy` marks it safe |
| `pr-policy-merge-method` | No | `squash` | Merge method for `pr-policy-merge`: `merge`, `squash`, or `rebase` |
| `release-dry-run` | No | `false` | Preview the release without making changes |
| `release-branch` | No | `main` | Branch that releases are allowed from |
| `release-head` | No | `false` | Finish a release at the current HEAD/tag with `--head` |
| `release-exact` | No | `false` | Release exactly the checked-out commit with `--exact`, even when `release-branch` has moved past it |
| `release-from-artifacts` | No | | Publish existing artifacts with `--from-artifacts <path>` |
| `npm-token` | No | | Optional npm registry token fallback for `release.publish`; omitted for npm trusted publishing/OIDC |
| `release-skip-publish` | No | `false` | Skip package and publish steps |
| `release-skip-github-release` | No | `false` | Skip GitHub Release creation |
| `release-verify-github-release` | No | `true` | Verify that a successful release has a GitHub Release |

Quality command inputs `lint`, `test`, and `build` are action-level shorthand. Homeboy Action runs them through Homeboy's review umbrella, for example `commands: test` emits `homeboy review test <component> --path <workspace>`. Commands that remain top-level in Homeboy, including `bench`, are emitted as top-level commands.

### Legacy extension pins

With the default `extension-source`, the action selects the frozen
`Extra-Chill/homeboy-extensions` repository before installation only if the
selected Homeboy is older than `0.438.0` (the first release with nested
extension roots), or GitHub confirms that an `extension-ref` commit SHA is
missing from `Extra-Chill/homeboy`. The action warns why and how to move the
pin: use Homeboy `0.438.0` or newer and, if pinned, a monorepo ref such as
`wordpress-vX.Y.Z`.

If the commit lookup is inconclusive, the action keeps the monorepo as the
source. An install failure stops the action with the original error and exit
code before any release step; it does not trigger an install from another
repository.

## Outputs

| Output | Description |
|--------|-------------|
| `results` | JSON object with pass/fail for each command (e.g. `{"lint":"pass","test":"fail"}`) |
| `binary-source` | How the binary was obtained: `source`, `fallback`, or `release` |
| `provisioning-reused` | Whether this invocation reused provisioning from an earlier invocation in the same job (`true`/`false`) |
| `released` | Whether a release was created (`true`/`false`) |
| `release-version` | The released version number (e.g. `1.2.3`) |
| `release-tag` | The release git tag (e.g. `v1.2.3`) |
| `release-bump-type` | The bump type used (`patch`, `minor`, `major`) |
| `pr-policy-safe` | Whether the PR policy marked the PR safe for auto-merge (`true`/`false`) |
| `pr-policy-merged` | Whether the PR policy gate merged the PR (`true`/`false`) |
| `pr-policy-report` | Markdown summary from the PR policy gate |

### Using the installed toolchain in your own steps

The action installs the Homeboy CLI and its extensions, and phpunit, phpcs,
wpcs, phpstan and the WordPress stubs all live inside an extension rather than
in your repository. After the action runs, it publishes where they are:

| Variable | Meaning |
|----------|---------|
| `HOMEBOY_EXTENSIONS_ROOT` | Directory containing every installed extension |
| `HOMEBOY_EXTENSION_PATH` | The extension this invocation resolved (singular; `homeboy.json` may declare several) |
| `PATH` | Extended to include the resolved `homeboy` binary |

So a custom step can use the same tools CI uses, instead of your repository
declaring its own copies with pins free to drift:

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    commands: review test

- name: Run a bespoke suite with the shared phpunit
  run: |
    "$HOMEBOY_EXTENSION_PATH/vendor/bin/phpunit" \
      --configuration phpunit.xml.dist tests/MyCoordinatedTest.php
```

These are set by the action, so a step that needs them must run **after** it.
A step that must run earlier still needs its own tooling.

## Examples

### Review Lint Only (Fast PR Check)

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: wordpress
    commands: review lint
    args: --errors-only
    php-version: '8.3'
```

### Full Suite

```yaml
jobs:
  homeboy:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      extension: wordpress
      commands: review lint,review test
      php-version: '8.3'
      node-version: '20'
    secrets: inherit
```

### Scope

By default, `scope: auto` uses changed-file scope for pull requests and full-workspace scope for non-PR events. Set `scope: changed` to force changed-file scope when a pull request base SHA is available, or `scope: full` to scan the full workspace.

### PR Scoped Checks (Changed Files)

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: wordpress
    commands: review lint,review test
    php-version: '8.3'
    scope: 'changed'
```

### Split Jobs, Shared PR Comment

Use the reusable workflow for normal CI. Split jobs are still supported for
specialized cases, but the workflow author is responsible for dependency
semantics. Avoid chaining `lint -> test` with `needs` unless skipped
downstream checks are intentional.

```yaml
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: Extra-Chill/homeboy-action@v2
        with:
          extension: rust
          component: homeboy
          commands: review lint

  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: Extra-Chill/homeboy-action@v2
        with:
          extension: rust
          component: homeboy
          commands: review test

```

Both jobs write to the **same PR comment** automatically.

### Deterministic PR Policy Gate

Use `pr-policy` to classify whether a PR is safe for deterministic auto-merge after Homeboy checks pass. Homeboy core reads changed files from GitHub, applies repo-local author, branch, path, and content rules, then exposes `pr-policy-safe` and optionally merges the PR.

```yaml
- uses: actions/checkout@v6

- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: wordpress
    commands: review lint,review test
    pr-policy: .homeboy/pr-policy.yml
    pr-policy-merge: 'true'
    pr-policy-merge-method: squash
```

Example policy:

```yaml
merge:
  title: World PR merge policy
  allowed_authors:
    - github-actions[bot]
  allowed_head_branches:
    - world-day/**
  allowed_paths:
    - content/**
    - themes/world-of-wordpress/patterns/**
  blocked_paths:
    - .github/**
    - bundles/**
    - plugins/**
  blocked_content_patterns:
    - 'eval[[:space:]]*\('
    - 'shell_exec[[:space:]]*\('
  require_same_repository: true
  delete_branch_on_merge: true
```

Flat policy files from earlier action versions continue to work as merge policies. The gate fails closed for missing policy, unknown changed files, blocked paths, unexpected authors, fork PRs when `require_same_repository` is true, or blocked content patterns. Unsafe PRs are not merged; the action still emits outputs so a workflow can decide whether to fail, comment, or route to human review.

### Continuous Release with Quality Gate

Full example with quality checks before release and cargo-dist builds after:

```yaml
name: Release
on:
  push:
    branches: [main]
  workflow_dispatch:
    inputs:
      dry-run:
        type: boolean
        default: false

concurrency:
  group: release
  cancel-in-progress: false

jobs:
  # Fast exit if nothing to release
  check:
    runs-on: ubuntu-latest
    outputs:
      should-release: ${{ steps.check.outputs.should-release }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - name: Check for releasable commits
        id: check
        run: |
          # ... scan conventional commits since last tag
          # Set should-release=true if fix:/feat:/breaking commits exist

  # Quality gate (only if releasing)
  gate:
    needs: check
    if: needs.check.outputs.should-release == 'true'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - run: cargo fmt --check && cargo clippy && cargo test
      - uses: Extra-Chill/homeboy-action@v2
        with:
          source: '.'
          extension: rust
          commands: review test

  # Version bump + changelog + tag
  prepare:
    needs: [check, gate]
    runs-on: ubuntu-latest
    outputs:
      released: ${{ steps.release.outputs.released }}
      release-tag: ${{ steps.release.outputs.release-tag }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          token: ${{ secrets.GITHUB_TOKEN }}
      - uses: Extra-Chill/homeboy-action@v2
        id: release
        with:
          extension: rust
          commands: release

  # Build artifacts (only if released)
  build:
    needs: prepare
    if: needs.prepare.outputs.released == 'true'
    # ... cargo-dist, upload artifacts

  # Publish prebuilt artifacts through Homeboy release.publish
  publish:
    needs: [prepare, build]
    if: needs.prepare.outputs.released == 'true'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          ref: ${{ needs.prepare.outputs.release-tag }}
          fetch-depth: 0
      - uses: actions/download-artifact@v7
        with:
          pattern: artifacts-*
          path: artifacts
          merge-multiple: true
      - uses: Extra-Chill/homeboy-action@v2
        with:
          source: '.'
          extension: rust
          commands: release
          release-head: 'true'
          release-from-artifacts: artifacts
```

### Deploy from CI

Operations commands (`deploy`) need a Homeboy **project** (server id,
base path, component attachments) and a **server** (host, user, port), which a
fresh runner does not have. Check a Homeboy config root into the repository
and point `config-dir` at it; the action exports `HOMEBOY_CONFIG_ROOT`
(homeboy#14783) so every homeboy invocation in the run resolves from it. Nothing
is copied and the runner user's real config is never read.

```
deploy/homeboy/
├── projects/
│   └── my-site/
│       └── my-site.json      # domain, server_id, base_path, path_roots, components[]
├── servers/
│   └── prod.json             # id, host, user, port, identity_file: null
└── components/
    └── my-plugin.json        # id, remote_url (GitHub), remote_path
```

Host, user, and port are not secrets. Leave `identity_file` as `null` and
supply the key through `ssh-key`, which loads it into an agent for the run.

Attachments in `components[]` need only `id` and `remote_path`; leave
`local_path` empty. With a GitHub `remote_url` in the standalone registry
entry, Homeboy resolves the component's `homeboy.json` and release asset from
the repository at the tag — no source checkout on the runner
(homeboy#14782). Homeboy needs a GitHub token for that; the runner's
`GITHUB_TOKEN` covers public and org repositories.

```yaml
name: Deploy
on:
  workflow_dispatch:
    inputs:
      component: { type: string, required: true }
      version:   { type: string, required: true }

concurrency:
  group: deploy-my-site
  cancel-in-progress: false

permissions:
  contents: read

jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: Extra-Chill/homeboy-action@v2
        with:
          config-dir: deploy/homeboy
          ssh-key: ${{ secrets.DEPLOY_SSH_KEY }}
          ssh-known-hosts: ${{ secrets.DEPLOY_KNOWN_HOSTS }}
          commands: deploy my-site ${{ inputs.component }} --version ${{ inputs.version }}
```

`config-dir` fails the run before any command if `<config-dir>/projects` is
missing, and prints the project and server ids it found. The reusable
`ci.yml` and `release.yml` workflows forward the same input.

### Recommended CI Profile

Prefer two lanes:

1. **PR lane:** fast, scoped feedback for the author.
2. **Main lane:** full-suite signal when something reaches `main`.

This keeps PR comments lightweight while the main lane still checks the whole repository.

#### Two-workflow strategy

Use `homeboy-pr.yml` for scoped PR checks:

```yaml
name: Homeboy PR

on:
  pull_request:

concurrency:
  group: homeboy-pr-${{ github.event.pull_request.number || github.ref }}
  cancel-in-progress: true

jobs:
  quality:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0

      - uses: Extra-Chill/homeboy-action@v2
        with:
          extension: wordpress
          commands: review lint,review test
          scope: changed
          php-version: '8.3'
```

Use `homeboy-main.yml` for full checks:

```yaml
name: Homeboy Main

on:
  push:
    branches: [main]
  workflow_dispatch:

concurrency:
  group: homeboy-main-${{ github.ref }}
  cancel-in-progress: false

jobs:
  quality:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0

      - uses: Extra-Chill/homeboy-action@v2
        with:
          extension: wordpress
          commands: review lint,review test
          scope: full
          php-version: '8.3'
```

If you also run continuous release, keep release as its own workflow or separate job after the full quality gate. Release jobs should run `commands: release`; they should not be the only place full `review lint,review test` runs.

> **Avoid cron-based release triggers.** A `schedule` cron fires whether there are new commits or not. Push-to-main triggers the quality/release pipeline only when there is new code to evaluate.

#### Single workflow with default scope

If you prefer one workflow, keep the default `scope: auto` behavior:

```yaml
name: Homeboy CI

on:
  pull_request:
  push:
    branches: [main]
  workflow_dispatch:

jobs:
  quality:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0

      - uses: Extra-Chill/homeboy-action@v2
        with:
          extension: wordpress
          commands: review lint,review test
          php-version: '8.3'
```

#### Compatibility notes

`scope: changed` is a thin wrapper around the Homeboy CLI. When a pull request base SHA is available, the action resolves the base SHA and passes `--changed-since <base-sha>` to Homeboy for scoped commands.

Use changed scope for a command only when the installed Homeboy CLI and extension implement changed-file semantics for that command. If a command does not support changed scope yet, prefer one of these patterns:

- Omit that command from the PR lane and keep it in the main lane.
- Run that command with `scope: full` in a separate PR job if the runtime cost is acceptable.
- Fix changed-scope support in Homeboy or the extension rather than emulating it in workflow YAML.

The action does **not** probe for or emulate missing CLI features. If the installed Homeboy version does not support a requested scoped command, that is a Homeboy CLI compatibility problem to fix in Homeboy itself.

When a PR changes a test-harness config file (`.github/workflows/**`, `homeboy.json`, phpunit/jest/vitest/playwright configs), Homeboy's changed-scope Test phase selects zero tests and fails closed with finding `changed_scope_zero_tests_for_harness_change` — a zero-test run cannot prove the harness itself still works. The action detects that finding on Homeboy's own structured output and re-runs the Test phase without `--changed-since` (the full suite), passing when it is green. A source-only PR is unaffected and keeps using changed-scope selection. If differential gating is also enabled and the candidate still fails after that retry, the baseline comparison for that same command drops its scope too, so a pre-existing failure at the base ref isn't blamed on the PR.

### Differential gating

Set `differential-gating: 'true'` to make `review lint` and `review test` checks compare against a base commit instead of failing solely because the current branch has existing debt:

```yaml
- uses: Extra-Chill/homeboy-action@v2
  with:
    extension: rust
    commands: review test,review lint
    differential-gating: 'true'
```

The base is the merge base on pull requests and merge groups, and `github.event.before` on pushes:

1. The requested commands run on the candidate with its normal `scope`; a push stays full scope.
2. For each `review lint`/`review test` command the candidate failed, the action temporarily checks out the base commit in the same workspace and captures the same command's JSON.
3. The final gate accepts a failure when the candidate is no worse than the base.

A push runs without a baseline, and its own result stands, when `before` is all zeros (a new branch) or cannot be fetched. Invocations that include `release` or run only operations commands never get a push baseline. The reusable workflow applies push baselines in monorepo (`components`) mode; its single-component jobs compare only on pull requests and merge groups.

If the baseline checkout cannot be run safely or the structured counts cannot be parsed, the original failure is preserved.

### PR Comment Identity

PR comments are posted only with `app-token`. This keeps Homeboy comments under the `homeboy-ci[bot]` identity and avoids silently falling back to `github-actions[bot]`. Configure `app-token` with `actions/create-github-app-token`; when it is unavailable, checks still run but the comment step is skipped with a warning.

### Fork PR Note

On fork-based pull requests, GitHub App secrets may be unavailable. Homeboy Action treats the PR comment step as best-effort — lint/test execution still runs and determines job pass/fail.

## Failure Digest

On failed runs, Homeboy Action emits a **Failure Digest** to the job summary and PR comment:

- Tooling versions (Homeboy CLI, extension source/revision, action ref)
- Failed test count + top failed tests
- Links back to the full workflow run logs

When multiple jobs invoke Homeboy Action on the same PR, they **merge into one shared PR comment** by default.

## How It Works

1. **Installs Homeboy** — Downloads the correct binary for your runner from GitHub Releases (or builds from source with `source: '.'`)
2. **Installs and sets up extensions** — Materializes the extension trees for runtime detection, then runs extension setup after PHP, Node.js, and the declared package manager are available. Operations-only invocations (`deploy`, `git`) skip extension setup unless `extension-setup: always` is set.
3. **Validates Portable Config** — Requires `homeboy.json` at repo root
4. **Runs Commands** — Executes each command with `--path` pointing at your workspace
5. **Release** — If `commands` includes `release`, checks for releasable commits, bumps version, generates changelog, tags, pushes, and creates a GitHub Release

When a job invokes the action more than once (for example gate, deploy, then
verify), later invocations with the same provisioning inputs (`version`,
`source`, `binary-path`, `extension`, `extension-source`, `extension-ref`,
`php-version`, `node-version`, `auto-setup`, `prepare-only`, component and
`homeboy.json`) skip Homeboy/extension install, runtime detection, PHP/Node
setup and dependency setup. A marker under `RUNNER_TEMP` records the first
invocation's provisioning and is checked against the installed binary and
extension before reuse; any changed input or replaced install provisions
again.

The release-binary cache is saved after provisioning and before commands can
change the extension tree. Older CLI pins without `extension refresh --skip-setup`
still run setup during a fresh install as well as after runtime provisioning.

### Extension CI caches

An extension can declare reconstructable CI state under `ci.cache` in its
manifest (`namespace`, `paths[]` with a `root` of `component`, `home` or
`homeboy-data`, an optional `env` exported with the resolved path, and
`key_files[]`). The action resolves it with `homeboy extension show`:

- **Lockfile-keyed** (default): restored and saved by `actions/cache` under
  `<os>-<namespace>-quality-<hash of key_files>`, with key files read from the
  configured component.
- **Rolling** (`"rolling": true`): for content-addressed download stores, which
  stay valid across lockfile changes and may be filled by installs for
  components other than the configured one (for example `deploy --ref
  <sha> --outdated` hydrating changed monorepo components). The newest
  `<os>-<namespace>-rolling-*` entry is restored (skipped when the store
  already holds files), and right after the commands run (whatever their
  outcome, dry runs included) the store is saved under a key derived from its
  file listing, only when the commands added files and the run is on the
  repository's default branch. Pull requests and other branches restore the
  newest default-branch entry read-only, so their ref-scoped copies cannot
  evict the caches every ref depends on. `key_files` are optional.
  Cache download stores only, never installed trees.

  Restore only ever takes the newest rolling entry, so after a successful
  save the action deletes the older `<os>-<namespace>-rolling-*` entries on
  the same ref through the Actions cache API with the job token (entries
  created after the one just saved, such as a concurrent matrix job's, are
  kept). This needs `actions: write` on the default-branch workflow:

  ```yaml
  permissions:
    contents: read
    actions: write
  ```

  Pruning is best-effort: without the permission, or when a delete fails, it
  logs a warning and the run continues.

## Process Containment

Every command runs under a supervisor that bounds it with `execution-timeout-seconds`
and refuses to report a pass for a command whose descendants outlived it. The
kernel primitives that make containment provable are not portable, so the
supervisor selects a backend from the runner platform and names it in the job log.
A real execution timeout with successful cleanup returns **124**. A command that
exits successfully but leaves a live descendant for the supervisor to terminate
returns **125** (containment failure); the log names each identifiable leftover
process by command and PID. Exit **125** also means cleanup could not be proven.

**Linux runners** get `subreaper-reparented pidfd containment`. `PR_SET_CHILD_SUBREAPER`
reparents every orphaned descendant onto the supervisor, so the process tree
always leads back to it, and pidfds signal that tree with no PID-reuse window.
This is the strongest guarantee available and remains the default everywhere it
can be established.

**macOS and other POSIX runners** get `session-scoped termination with
inherited-descriptor containment proof`. Darwin has neither a subreaper nor
pidfds, so termination and proof are separated:

- **Termination** works through the command's own session and process group, plus
  its parent chain. That covers every descendant which did not deliberately
  detach — including a double-fork reparented to `launchd`, because it keeps the
  inherited process group.
- **Proof** works through an inherited pipe. The command is spawned holding the
  write end of a pipe the supervisor keeps the read end of, and every descendant
  inherits that descriptor across `fork` and `exec`. EOF is positive evidence that
  nothing is left holding it, including a descendant that detached far enough that
  no scan of the process table could name it.

A command whose descendant escapes the session and keeps the descriptor open past
`cleanup-timeout-seconds` **fails with exit 125** and a `could not prove descendant
containment` error. That is deliberate: the supervisor cannot signal a descendant
it cannot name, so it refuses to certify the command rather than laundering the
escape into a pass. Ordinary builds — including Xcode builds driven through
`HOMEBOY_NODE_BUILD_COMMAND` — release the descriptor when they exit and are
unaffected.

macOS-native gates therefore work the same way as Linux ones:

```yaml
jobs:
  build:
    runs-on: macos-latest
    steps:
      - uses: actions/checkout@v6
      - uses: Extra-Chill/homeboy-action@v2
        with:
          commands: review build
          component: my-app
        env:
          HOMEBOY_NODE_BUILD_COMMAND: xcodebuild -scheme MyApp build
```

## Requirements

- Homeboy must have published releases with binary artifacts (uses `cargo-dist`)
- Extensions must be installable via `homeboy extension install`
- For WordPress: PHP must be available (use `php-version` input or set up separately)
- Repository must include `homeboy.json` at root with a top-level `id`

### WordPress PHP compatibility

Set `php-version` to match your project's `composer.json` constraint. Modern WordPress plugin development targets **PHP 8.3+** — PHPUnit 12 and many current dependencies require it.

```yaml
php-version: '8.3'
```

If CI fails with `requires php >= X.Y`, either:
- Set `php-version` to `X.Y` or higher in your workflow, or
- Adjust the dependency constraint in `composer.json`

Common mismatch: PHPUnit 12 requires PHP >= 8.3. If your workflow uses `php-version: '8.2'`, either upgrade to 8.3 or pin PHPUnit to `^11` in `require-dev`.

## License

MIT
