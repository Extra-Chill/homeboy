# Repository layout

Homeboy, its extensions, and the desktop app live in this one repository.

| Path | Contents | Releases | CI |
|---|---|---|---|
| `crates/`, root `Cargo.toml` | The Homeboy CLI and its internal crates | `release.yml`, tagged `vX.Y.Z` | `ci.yml` (skips extension- and desktop-only changes) |
| `extensions/` | The extensions (`wordpress`, `rust`, `nodejs`, …) | `extensions-release.yml`, tagged `<extension-id>-vX.Y.Z` | `extensions-self-checks.yml`, `extensions-wp-codebox-test-runtime-canary.yml` |
| `desktop/` | The macOS app | `extensions-release.yml`, tagged `homeboy-desktop-vX.Y.Z` (tag and changelog; no signed DMG yet) | `desktop.yml` (macOS build and contract tests) |
| `action/` | The GitHub Action | `action-release.yml`, tagged `homeboy-action-vX.Y.Z`, then published to `Extra-Chill/homeboy-action` as `vX.Y.Z` | `action-ci.yml` |

`extensions/` and `desktop/` carry their full history, so
`git log -- extensions/wordpress` and `git blame` work. Their repository-wide
tags are `homeboy-extensions-v*` and `homeboy-desktop-v*`, so they never
collide with core's `vX.Y.Z`; per-extension tags are `<extension-id>-vX.Y.Z`.

## How the parts stay separate

- Root `homeboy.json` sets `scopes.defaults.exclude` to `extensions` and
  `desktop`, so core's release, lint, and test ignore commits under those paths.
- Root `Cargo.toml` excludes `extensions` from the workspace. The Rust
  extension's test fixtures are standalone Cargo projects.
- Extension self-checks source core's runtime helpers
  (`crates/homeboy-core/src/extension/runtime/`) from the same checkout. A
  change there runs the extension checks as well.

## Core release test evidence

Before preparing a new core release, `.github/workflows/release.yml` requires
both Lint and a passing full Test suite for the candidate commit. Test runs
at full scope on pushes to `main` and on manual dispatches alike: a release
ships the whole component, so a previous-push diff must neither narrow the
test evidence nor make the release depend on changed-scope selection. PR CI
still uses changed scope for fast feedback. The separate Lint gate is unchanged.

Recovery of an existing release tag resumes publication without rerunning the
quality gates; it does not prepare a new release.

## Extension release order

Before tagging an extension, `extensions-release.yml` asks the latest published
Homeboy binary to read its checkout manifest in an isolated config root. This
runs no extension setup and does not apply to the desktop app. Each manifest
that Homeboy refuses holds only its own component release. After a core release
verifies, it dispatches the extension workflow if the latest completed run on
the default branch failed.

## Installing extensions

`homeboy extension install https://github.com/Extra-Chill/homeboy --id wordpress`
finds the extension under `extensions/` and clones only that path. The old
`Extra-Chill/homeboy-extensions` URL keeps working for existing installs.
Repeat `--id` (`--id wordpress --id rust`) to install several extensions from
one fetch of the repository; `homeboy upgrade --upgrade-runner <runner-id>` does this on selected runners.

## Reusable workflows

`actions-run-once.yml` is a reusable (`workflow_call`) workflow, so it lives in
the root `.github/workflows/`.
Call them as `Extra-Chill/homeboy/.github/workflows/<name>@<ref>`; see
[reusable-workflows.md](reusable-workflows.md). Pins to the old
`Extra-Chill/homeboy-extensions/.github/workflows/...` paths keep resolving from
the frozen repository.

## The action

`action/` is developed here and **published** to `Extra-Chill/homeboy-action`,
because callers resolve `uses: Extra-Chill/homeboy-action@v2`. Its imported
history has rewritten SHAs, so the published repository does not mirror this
history. Instead, `scripts/publish-action-mirror.sh` appends one commit per
release whose tree is exactly `action/` at `homeboy-action-vX.Y.Z`, and tags
it `vX.Y.Z`. Nothing is force-pushed, so every older tag and pinned SHA in the
published repository keeps working.

`action-release.yml` runs the self-tests, releases, publishes, creates the
GitHub release there, waits for that repository's consumer contract on the new
tag, and only then moves `v2`. Re-publish an existing version with
`gh workflow run action-release.yml -f publish_version=X.Y.Z`. The published
repository is frozen; the publish job pushes with the `HOMEBOY_ACTION_DEPLOY_KEY`
write deploy key (on the freeze bypass list), because releases can change
`.github/workflows/` files and the `homeboy-ci` app has no `workflows` permission.

The action's major version tracks its own consumer contract: the `action.yml`
inputs and outputs and the `workflow_call` inputs, outputs and secrets of its
reusable workflows. A breaking Homeboy CLI commit that the action absorbs
without changing that contract releases as a minor
(`action/scripts/release/contract-bump.py`). Removing an input, output or
secret, making one required, or changing an input's type still needs an
explicit `-f bump=major`.
