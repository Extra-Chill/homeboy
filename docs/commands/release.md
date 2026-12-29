# `homeboy release`

## Synopsis

```sh
homeboy release [OPTIONS] [COMPONENTS]...
homeboy release version show [<component_id>] [--path <path>]
homeboy release changes [<component_id>] [--path <path>] [--since <tag>] [--git-diffs]
homeboy release contains [<component_id>] <commit> [--path <path>]
homeboy release gap [<component_id>] [--path <path>]
homeboy release readiness list <component_id>
homeboy release changelog show [<component_id>]
homeboy release changelog show <component_id> --since <ver> [--until <ver>]
homeboy release artifact-source-authority <component_id> --dir <DIR> --tag <TAG> --version <VERSION> --commit <SHA>
homeboy release resolve <repository> --prefix <tag-prefix>
```

Put release helpers before component IDs (for example, `homeboy release version show php-transformer`). A helper name after a positional component ID is rejected before release planning.

By default Homeboy auto-detects the bump from commit history. Use `--bump <major|minor|patch|VERSION>` to force a bump type or explicit version.

### Commit types

Breaking commits recommend a major bump, `feat` a minor bump, and `fix` or
other code commit types a patch. `docs`, `chore`, merge, and release commits do
not normally trigger a release.

Exception: `chore(deps): ...` recommends a patch when that commit changes a
`dependency_stack` entry's declared `lock.path` (relative to the component).
This lets merged dependency-refresh PRs ship, including consumers using
`release.refresh_dependencies: true`. The exception does not require that flag:
it describes an already-committed refresh, not an instruction to refresh again.
A `chore(deps)` touching only other files, or a plain `chore` even when it changes
a lock, remains non-releasable. Larger commit-derived bumps still take precedence.

## Dependency refresh

Opt in per component in `homeboy.json`:

```json
{
  "release": { "refresh_dependencies": true }
}
```

Before computing the next version, release previews the same implementation as
`homeboy component deps stack refresh`, using the component's declared `dependency_stack`.
Each refreshed edge contributes `Update <package> to <version>` under `Changed`.
Homeboy reads the upstream changelog at the selected release tag (not the default
branch) and nests entries in `(old version, new version]` under the update, newest
release first. It includes at most ten upstream entries per update and adds
`and N more` when there are more. If the changelog cannot be read, the release
keeps the version-only entry and reports a warning rather than failing.
Nonbreaking updates alone are releasable (patch by default), even
when HEAD is the previous release tag. Existing commit-derived bumps still apply.
With no behind edges, release planning is unchanged.

The executable `deps.stack.refresh` plan step runs after preflights and before
changelog/version mutation. It uses the normal update/install/rebuild/post-update
path; manifest and lockfile changes join the release commit, without a separate
refresh commit or push. Custom update commands retain their normal semantics.
When refresh changes dependencies, `post_refresh.test` reruns the component's
normal test quality check (`scripts.test`, or the same `review test` runner as
preflight) against the refreshed tree before changelog/version changes and tagging.
This check also runs for version-file pins and tag-only releases, independently
of artifact gates and preflight `--skip-checks`. Failure aborts release without
creating a tag. With no behind edges, no extra test step is added.
The release rechecks its preview before applying; changed upstream resolution
requires replanning. `--dry-run` only previews and never runs update commands.

**Safety policy:** release skips dependency updates with breaking (`true`) or
unknown (`null`) range verdicts. It keeps those versions pinned and reports each
skip and its reason in the release output and logs. Skipped updates do not trigger
a release on their own; review them separately in the dependency-refresh PR.
Unresolvable or failed edges still block release. This policy does not change
`homeboy component deps stack refresh`. In-release refresh does not run in `--head` or
prepared-release resume mode.

## Cascade releases

Preview a root release and its dependents before authorizing any mutation:

```sh
homeboy release <component> --path <checkout> --cascade --dry-run
homeboy release <component> --path <checkout> --cascade --apply --cascade-plan <ID>
```

The preview returns `data.cascade_plan`, including the plan `id`, whether the
whole cascade is `applicable`, and topologically ordered `nodes`. Each node
reports the checkout, source revision, versions, tag, required preflight gates,
and incoming pin changes where those details can be resolved. Use the per-node
`preview_command` or `release_command` for independent releases. For dependents,
review and commit their listed pin changes before using the release command.

Preview reads registered components, explicit `dependency_stack` edges, and
package identities and pins exposed by declarative dependency adapters. It does
not run dependency scripts, package managers, gates, or extension actions, and
it queries remote refs without fetching. Declare an explicit stack edge if a
dependency is known only to a script or points to an unregistered component.
Ambiguous ownership, unresolved pins, and release policies requiring separate
work are reported rather than guessed. Sync missing history or tags yourself,
then rerun the preview. A dependency cycle prevents a valid plan.

Apply requires the ID from a fresh preview and the same release options. It
refuses stale or inapplicable plans before release, and stops on the first
failed node; it does not roll back releases already published. Cascading apply
requires clean default-branch checkouts, local gates, and supported pin updates.
Use independent releases for CI-owned, protected-branch, or staged releases.

## Options

- `--dry-run`: Preview the release plan without executing
- `--cascade`: Include downstream dependency pin updates and releases for a single root
- `--cascade-plan <ID>`: Verify the reviewed cascade plan before applying it with `--cascade --apply`
- `--project <PROJECT>` / `-p <PROJECT>`: Release components from a project
- `--outdated`: With `--project`, release only components with unreleased commits
- `--path <PATH>`: Override local path for a single-component release
- `--apply`: Confirm risky real release modes such as `--deploy`, `--recover`, `--retag`, `--head`, or bare `--skip-checks`
- `--deploy`: Deploy this component to all projects that use it after release
- `--recover`: Recover from an interrupted release
- `--package-only`: Regenerate release assets for an existing tag at the checked-out commit; use with `--head --tag <TAG> --apply`
- `--tag <TAG>`: Existing release tag to use with `--package-only`
- `--head`: Finish a release at its tagged commit or tag and finish a verified protected-branch release PR merge
- `--single-push`: Release several components of one repository with one release commit and one push; see [Release several components with one push](#release-several-components-with-one-push)
- `--exact`: Release exactly the checked-out commit, even when the default branch has moved past it; see [Release a tested commit while the default branch moves](#release-a-tested-commit-while-the-default-branch-moves)
- `--prepare-only`: With `--exact`, leave the version commit and tag in the current checkout without pushing or publishing.
- `--push-prepared <SOURCE_SHA>`: With `--exact --apply`, verify and push the prepared HEAD and its tag without rebuilding or publishing.
- `--from-artifacts <DIR>`: With `--head`, attach/publish existing artifacts from a source-authority manifest in this directory instead of running `release.package`
- `--skip-checks`: Skip pre-release lint/test checks
- `--bump <BUMP>`: Force `major`, `minor`, `patch`, or an explicit version like `2.0.0`
- `--force-lower-bump`: Allow a forced bump lower than the commit-derived recommendation
- `--skip-publish`: Skip publish/package steps; useful when CI publishes after the tag is pushed
- `--no-github-release`: Skip GitHub Release creation while still tagging and pushing
- `--git-identity <IDENTITY>`: Configure git identity for release commits/tags; use `bot` or `Name <email>`

## Description

`homeboy release` executes component releases: detects or applies a version bump, finalizes generated changelog entries, commits, tags, pushes, and optionally publishes release artifacts. Use `--dry-run` to preview the release plan without making changes.

When the newest matching release tag is reachable from `HEAD` but all configured source version targets lag it, Homeboy previews and then reconciles every target to that tag's version as the first release-owned mutation before applying the requested bump. This recovers an externally-created release without reusing a tag. Higher tags on unreachable history, conflicting targets, malformed versions, and non-advancing targets still refuse.

If a release stops after committing the version and finalizing the changelog but before tagging, a normal retry identifies the prepared version instead of planning another bump. From a clean checkout of that commit on the default branch, verify that its tag and GitHub Release are absent. Run `homeboy release <component_id> --recover --apply` to create and push the tag, then `homeboy release <component_id> --head --apply` to finish publication. Pass `--path .` to both commands if you are working in a checkout other than the registered component path. Recovery's `git_recovered` result means the Git repair is complete, not that the release was published.

If the remote branch advances after packaging, Homeboy rebases the release commit once, updates its changelog, and reruns the planned packaging, artifact authority, and release gates before pushing the branch and tag together. The release summary reports the concurrent advance. A failed rebuild or gate, a rebase conflict, or a second rejected push leaves the release unpublished and rolls back the checkout and local release tag.

`--head` can finish releases where another step already created the release commit and tag, but Homeboy should still own the rest of the release lifecycle. In that case, it keeps the safe preflight checks, skips changelog/version/git mutation steps, populates release state from the version and tag at HEAD, then runs `release.package` (unless `--from-artifacts` is provided), `github.release`, `release.publish`, cleanup, and post-release hooks through the normal pipeline.

`--protected-branch` prepares and pushes `release/<tag>`, then opens the release PR without creating a tag. If PR creation fails after the branch is pushed, rerun the same prepare command from that branch: `homeboy release <component_id> --protected-branch --apply`. Homeboy verifies that the checked-out branch matches the version-derived release branch, its remote ref, and the expected release commit before retrying only the branch/PR boundary. After the PR is merged, check out its merge or squash commit and run `homeboy release <component_id> --head --apply`. If the version-derived tag is missing, Homeboy verifies that HEAD is the exact merged commit of `release/<tag>` into the default branch and is reachable from that branch. It creates and pushes only the release tag, then continues packaging and publishing. `--protected-branch --head --apply` remains supported.

GitHub Release uploads, registry publishing, and release deployment refuse artifacts whose recorded build commit differs from the remote tag. Artifacts supplied with `--from-artifacts` stay tied to their commit, so later commits on the branch do not affect the release.

GitHub Release asset uploads use a 30-minute timeout by default. Set `HOMEBOY_GITHUB_RELEASE_UPLOAD_TIMEOUT_SECS` to a positive number of seconds when a slower connection or larger release assets need a longer budget. When `--head` finds an existing draft release, Homeboy resumes it, verifies attached asset metadata, and publishes it only after every requested asset is present.

`--head --package-only --tag <TAG> --apply` is for operator recovery when the release tag already exists but its release assets need to be regenerated. It requires the checked-out `HEAD` to match the existing tag, runs the component build and extension-owned `release.package` actions, copies every release asset into Homeboy's artifact root under `release-packages/<component>/<tag>/`, writes `manifest.json`, and prints both paths. The manifest is a versioned `homeboy.package-recovery` inventory bound to its component, tag, version, and commit; finalization rejects it unless all four match the active tagged HEAD and every declared SHA-256 matches the durable bytes. This recovery does not create tags, push history, create GitHub Releases, publish registries, deploy, or clean up the component build output.

External CI artifacts must also provide `manifest.json`; bare directories are rejected. Use schema `homeboy.artifact-source-authority`, schema version `1`, the active `component_id`, `tag`, `version`, and `commit`, plus an `artifacts` array. Each artifact must name a file inside the directory and include its exact `sha256`. For example:

```json
{
  "schema": "homeboy.artifact-source-authority",
  "schema_version": 1,
  "component_id": "example-plugin",
  "tag": "v1.2.3",
  "version": "1.2.3",
  "commit": "<tagged HEAD SHA>",
  "artifacts": [{ "path": "example-plugin.zip", "sha256": "<64-char SHA-256>" }]
}
```

`release artifact-source-authority` writes this inventory for a completed artifact directory. It recursively records every publication file (except `manifest.json`) in stable path order and binds its SHA-256 bytes to the supplied release identity. Use it after all platform artifacts have been assembled and before `--from-artifacts` finalization.

Release lint runs extension-provided linters in strict validation-dependency mode, including on a first release without a prior tag. Extensions still resolve their own dependencies; a stale-checkout warning blocks the release rather than silently affecting the lint result.

Risky real release modes require explicit `--apply`: `--deploy`, `--recover`, `--retag`, `--head`, and bare `--skip-checks`. Dry-run previews never require `--apply`, and granular skips such as `--skip-checks=lint` keep the normal release flow because other quality gates remain active.

When `--bump` requests a lower keyword bump than Homeboy detects from releasable commits, release execution requires confirmation in an interactive terminal. Non-interactive runs must pass `--force-lower-bump`; otherwise Homeboy refuses before creating release artifacts, commits, tags, or pushes. Dry-run still returns the plan and semver recommendation for review.

## Recommended Workflow

```sh
# 1. Review changes since last release
homeboy release changes <component_id>

# 2. Preview the release (validates configuration, shows plan)
homeboy release <component_id> --dry-run

# 3. Execute the release
homeboy release <component_id>
```

## Lifecycle Helpers

### `version show`

`homeboy release version show` reports the current version for a component discovered from the current directory, an explicit component ID, or an explicit `--path`. If no component can be discovered, it reports the Homeboy binary version.

### `changes`

`homeboy release changes` shows commits since the latest git tag for one component, multiple components, or all components attached to a project. It accepts the same modes as the former standalone changes command: `--json`, `--project`, `--path`, `--since`, and `--git-diffs`.

### `changelog show`

`homeboy release changelog show` prints Homeboy's embedded changelog, or a component changelog when a component ID is provided. The release pipeline owns changelog generation from conventional commits; feature PRs should describe changes in commit messages rather than editing `CHANGELOG.md` manually.

With `--since <ver>` (and optionally `--until <ver>`), it returns the structured entries for versions in the half-open range `(since, until]`, newest first, instead of the whole file. `until` defaults to the newest released section. Versions compare semantically, so skipped releases are included and a `since` version with no section of its own is fine. The JSON output carries `entries` (each `{version, type, text}`) and a rendered `markdown` string; `--human` prints the markdown. These are the same entries deploy reports as `results[].changes`.

```json
{
  "command": "ShowRange",
  "component_id": "data-machine-events",
  "changelog_path": "/path/to/docs/CHANGELOG.md",
  "since": "0.172.11",
  "until": "0.174.0",
  "entries": [
    { "version": "0.174.0", "type": "Added", "text": "classify TicketWeb venues as actionable extractor work" },
    { "version": "0.173.1", "type": "Fixed", "text": "reject tracker emails in venue contact parser" }
  ],
  "markdown": "## [0.174.0]\n### Added\n- classify TicketWeb venues as actionable extractor work\n..."
}
```

### `contains` — is my fix released yet?

`homeboy release contains` answers which release *first* contained a commit, and
whether the build in front of you is running it. Before it existed the answer was
hand-rolled `git merge-base --is-ancestor <sha> <tag>`, once per candidate tag.

```sh
homeboy release contains data-machine-code 6043c013d
homeboy release contains data-machine-code --issue 11702
```

`--issue <n>` resolves through the merged pull request that closed the issue, so
you do not have to find the sha first. That is the only part of the command that
touches the network; everything else is pure git against already-fetched tags.

The `status` field carries the verdict, and the four values map to different
actions:

| `status` | meaning | what to do |
| --- | --- | --- |
| `not_yet_released` | merged, but no release tag contains it | cut a release |
| `released_not_installed` | a release has it, this build predates that release | `homeboy upgrade` |
| `released_and_installed` | this build provably contains it | nothing |
| `released_install_unknown` | released, but the installed tag is not in this checkout | `git fetch --tags`, then re-ask |

"First released in" is the **earliest** release containing the commit, computed as
the minimum by semantic version over `git tag --contains`. Tags are not ordered by
ancestry — a patch cut from an older line can contain a commit a numerically later
tag does not — so neither the first line of `git tag --contains` nor
`git describe --contains` answers this question.

Every answered query exits 0. "Not yet released" is a legitimate answer, not a
command failure.

### `gap` — how far behind is this build?

```sh
homeboy release gap data-machine-code
```

The inverse query: the installed version, the newest release tag in the checkout,
how many releases and commits separate them, and whether that counts as behind at
all. A source build on an unreleased branch reports `ahead`, not `behind`.

Both commands accept a positional component target, `--path`, and
`--installed <version>`; `--component` remains available as an explicit selector.
Without `--installed`, Homeboy reports its running binary's embedded version,
not the source checkout's version (`version_source: "running_binary"`). Other
components report `checkout_version` with `version_source: "checkout"` and
wording `checkout <version>`; installed containment and gap remain unknown.
Deployment records are target-specific and cannot identify a unique installed
build for these targetless queries. `--installed` takes precedence and reports
`version_source: "override"`, so you can ask about a known installed version.

### `resolve` - discover a published release coordinate

`resolve` performs one bounded, read-only `git ls-remote --tags` query and
returns the newest stable tag in a namespace:

```sh
homeboy release resolve https://github.com/example/monorepo.git --prefix figma-transformer
```

The structured payload includes `repository`, `version`, `tag`, and the peeled
`commit`. Annotated tags use their peeled commit and lightweight tags use their
direct commit. Prereleases and malformed or non-matching tags are ignored. With
no matching tag, the payload has `"match": null` and exits successfully;
transport, authentication, and timeout failures return a non-zero error.

### Regenerate a package for an existing tag

```sh
# Check out the already-tagged commit, then rebuild just the release package.
git checkout v1.2.3
homeboy release <component_id> --head --package-only --tag v1.2.3 --apply
```

### Finish an already-tagged release

```sh
# Build/package artifacts somewhere else, then let Homeboy create/update the
# GitHub Release and run publish hooks without re-tagging.
homeboy release <component_id> --head --from-artifacts ./artifacts --skip-checks --apply
```

### Release a tested commit while the default branch moves

```bash
git switch --detach <tested-sha>
homeboy release <component_id> --exact
```

To build artifacts before pushing, split the exact release in two:

```bash
source_sha=$(git rev-parse HEAD)
homeboy release <component_id> --exact --prepare-only --apply
# Build from the resulting HEAD and keep the local tag (for example, in a Git bundle).
# After gates pass, check out that same prepared commit with its local tag:
homeboy release <component_id> --exact --push-prepared "$source_sha" --apply
```

Preparation reports `status: "prepared"` on success. The push requires the full
SHA of the sole parent and the version-derived tag pointing at HEAD. It pushes
only the branch and tag, merging into an advanced branch without moving the tag.
If another release took the version, the push fails with `release-version-taken`
in `data.result.run.result.steps[].data.reason` for `git.push`. Return to the
original source SHA, discard the stale local candidate tag, fetch the remote tags,
and prepare again. Build from the replacement tag; do not reuse the old artifacts.
If a newer release already contains the source, it reports `release-superseded`.

By default a release fast-forwards to the default branch tip, and rebases onto
it when the push loses a race, so it ships commits that landed after the source
was tested. `--exact` ships only the checked-out commit:

- The version commit and tag go directly on top of it, and artifacts are built
  from there.
- When the default branch is ahead, it receives the release through a merge
  commit. A push that loses a race merges again, up to five times.
- Commits that landed meanwhile are left for the next release, including their
  changelog entries and version bump.
- The commit must be on the default branch. If a newer release already contains
  it, the command skips with `release-superseded` and exits 0.

### Release several components with one push

```bash
homeboy release plugins/a plugins/b plugins/c --single-push --apply
```

Creates one release commit with every component's version bump and changelog
entries, points each component's tag at it, then pushes the default branch and
all tags in one atomic push. Targets are component IDs or
directories of the same repository. The checkout must be clean, on the default
branch, and without unpushed commits; Homeboy moves it to the remote tip first.

- The subject names the releases, such as
  `release: events v0.191.0, users v0.97.0`, and ends in `and N more` when it
  would get long. The body lists every component, version and tag.
- When only one component releases, the commit keeps the single-component format.
- A component that fails preparation leaves no change or tag. The others ship.
- If the branch moved before the push, the commit and tags are recreated on the
  new tip and pushed again, up to 5 attempts. Any other rejection is not retried.
  A push that never lands leaves no local or remote tags.
- Pushed components report `status: "pushed"` and count under `pushed` in the
  batch summary. Nothing is packaged or published yet: check out each tag and run
  `homeboy release <component> --head --apply`. Declared release gates still run
  against a packaged artifact before the tag.

### Recover an unpushed sibling tag

An interrupted release can leave a local tag on an abandoned sibling commit while
`HEAD` contains the recreated release commit and `origin` has no such tag.
`--recover` refuses this state without modifying it. Inspect both commits, delete
only the confirmed-abandoned local tag, check for an invalid GitHub Release, then
retry recovery:

```sh
git show --no-patch --decorate v1.2.3 HEAD
git tag -d v1.2.3
gh release view v1.2.3
homeboy release <component_id> --recover --apply
```

Deleting the local tag does not delete remote state. If a GitHub Release exists,
delete it deliberately before retrying; Homeboy never deletes remote release
state automatically during this recovery.

## Release Pipeline

The release command coordinates versioning, committing, tagging, and pushing.

## Pipeline steps

Release pipelines support two step types:

- **Core steps**: `build`, `changes`, `version`, `git.commit`, `git.tag`, `git.push`
- **Extension-backed steps**: publish/package/prepare behavior implemented by extension release actions such as `release.prepare`, `release.package`, or `release.publish.<target>`

### Core step: `git.commit`

Commits release changes (version bumps, changelog updates) before tagging.

**Auto-insert behavior**: If your pipeline has a `git.tag` step but no `git.commit` step, a `git.commit` step is automatically inserted before `git.tag`. This ensures version changes are committed before tagging.

**Default commit message**: `release: v{version}`

**Custom message**:
```json
{
  "id": "git.commit",
  "type": "git.commit",
  "config": {
    "message": "chore: release v1.2.3"
  }
}
```

### Declared release gates

A component may declare release gates in `homeboy.json` (`release.gates`).
Each gate is a command Homeboy runs from the component root against the exact
artifact the release will publish — after `release.package` (and artifact
authority) completes, and before the release tag is created. A failing gate
blocks the tag the way a failing test does.

```json
"release": {
  "gates": [
    { "id": "html-site-import",
      "artifact": { "profile": "html-site-import" },
      "run": "node tools/run-release-import-gate.mjs --zip {artifact}",
      "evidence": "release-import-gate-evidence" }
  ]
}
```

- Gates run in declaration order, fail-fast. A non-zero exit fails the release
  with the gate id and the tail of the gate's output; no tag or publication
  happens after a failed gate.
- `{artifact}` in `run` is replaced with the shell-quoted path of the selected
  artifact. Without an `artifact` selector the gate receives the release's
  primary artifact; `artifact.profile` matches built artifact file names (it
  must select exactly one), and `artifact.path` names an exact
  component-relative artifact path.
- `evidence` names a component-relative directory the gate writes. Homeboy
  copies it into the release run's durable artifacts under
  `release/<component>/<version>/gates/<gate-id>/` whether the gate passes or
  fails.
- `--dry-run` lists the planned gate steps without running them.
- A release that plans no packaged artifact (for example tag-only releases)
  skips declared gates with a warning instead of failing against nothing.

### Working tree requirements

Release requires a clean working tree, with two exceptions:

- **Changelog**: May have uncommitted entries (these will be finalized during release)
- **Version targets**: May be staged (though unusual)

These files are modified during the release anyway and included in the release commit.

Any other uncommitted changes will cause the release to fail with guidance to commit first.

### Extension-backed release behavior

Older release docs may mention generic `extension.run` steps. Current release
execution is intentionally narrower: the executable release plan is built from
known core steps plus extension-backed release actions declared in extension
manifests.

Use extension manifests for release-specific prepare, package, and publish
actions. Core keeps the release graph generic; extensions own platform-specific
work.

- `config.extension` is required.
- `config.inputs` is optional; each entry must include `id` and `value`.
- `config.args` is optional; each entry is a CLI arg string.
- Output includes `stdout`, `stderr`, `exitCode`, `success`, and the release payload.

### Release payload

All extension-backed release steps receive a shared payload:

```json
{
  "release": {
    "version": "1.2.3",
    "tag": "v1.2.3",
    "notes": "- Added feature",
    "component_id": "homeboy",
    "local_path": "/path/to/repo",
    "artifacts": [
      { "path": "dist/homeboy-macos.zip", "type": "binary", "platform": "macos" }
    ]
  }
}
```

When a step provides additional config, it is included as `payload.config` alongside `payload.release`.

## JSON output

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

With `--dry-run`:

```json
{
  "command": "release",
  "variant": "single",
  "result": {
    "component_id": "<component_id>",
    "bump_type": "patch",
    "dry_run": true,
    "no_tag": false,
    "no_push": false,
    "plan": {
      "component_id": "<component_id>",
      "enabled": true,
      "steps": [...],
      "warnings": [],
      "hints": []
    }
  }
}
```

Every dry-run result also carries `commit_plan`, the commit-level reasoning behind the preview, read from local history only. It is present for CI-owned components and for blocked or invalid plans (`skipped_reason: "release-plan-invalid"`):

- `latest_tag`, `range`: the release tag and the `<tag>..HEAD` range the commits come from
- `commits`: each commit in the component's release pathspec, with `sha`, `subject`, `category` (`breaking`, `feature`, `fix`, `docs`, ...), `bump` (absent when the commit is skipped), and `reason`
- `bump`, `bump_reason`: the effective bump and why the commits produce it
- `current_version`, `new_version`: the version before and after the bump
- `invalid_rules`: for an invalid plan, each validation rule (`rule`, `problem`) that rejected it

### CI / bot semver recommendation example

For automation, run a dry-run and persist the structured payload with the global
`--output <PATH>` flag:

```sh
homeboy --output release-plan.json release <component_id> --dry-run
```

Semver recommendation is exposed at:

- `data.result.plan.semver_recommendation`

Example payload:

```json
{
  "latest_tag": "v0.56.1",
  "range": "v0.56.1..HEAD",
  "commits": [
    {
      "sha": "abc1234",
      "subject": "feat(test): changed-since impact-scoped test execution",
      "commit_type": "feature",
      "breaking": false
    }
  ],
  "recommended_bump": "minor",
  "requested_bump": "patch",
  "is_underbump": true,
  "reasons": [
    "abc1234 feat(test): changed-since impact-scoped test execution"
  ]
}
```

Use this in CI to inspect Homeboy's commit-derived recommendation before tagging/publish. Pass `--bump` when automation or a maintainer needs to override the detected bump. If automation intentionally publishes a lower keyword bump than `recommended_bump`, pass `--force-lower-bump` with the release command.

Without `--dry-run`:

```json
{
  "command": "release",
  "variant": "single",
  "result": {
    "component_id": "<component_id>",
    "bump_type": "patch",
    "dry_run": false,
    "no_tag": false,
    "no_push": false,
    "run": {
      "status": "success",
      "warnings": [],
      "summary": {
        "total_steps": 5,
        "succeeded": 5,
        "failed": 0,
        "skipped": 0,
        "missing": 0,
        "next_actions": []
      },
      "steps": [...]
    }
  }
}
```

### Pipeline status values

- `success` - All steps completed successfully
- `partial_success` - Some steps succeeded, others failed (idempotent retry is safe)
- `failed` - All executed steps failed
- `skipped` - Pipeline disabled or all steps skipped due to failed dependencies
- `missing` - Required extension actions not found

### Skipped releases

When Homeboy classifies the commit range as having no releasable commits (e.g. docs-only or guidance-only changes), the release is skipped: no tag, no release commit, and no GitHub Release are produced. The command result reports `status: "skipped"` with a `skipped_reason` (`no-releasable-commits`, `major-requires-flag`, or `release-already-at-head`) and an actionable force hint.

A skipped release is **not** reported as success: the process exits with code `5` and the JSON envelope reports `success: false`, even though `data` still carries the full result payload. This lets operators and CI distinguish a no-op release from a real one. To force a release when the skip is intentional, re-run with `--bump` (the hint echoes the exact command, including flags like `--skip-checks`).

An explicit `--bump` always plans a new release, even when HEAD is already the component's tagged release commit or no commits touch the component since its last tag. Use it to rebuild artifacts after a tooling fix. With no commits, the changelog gets the entry `Rebuilt with homeboy <version>; no source changes`. To repair the publish steps of the existing tag instead, use `--head`.

### CI-owned releases

A component whose CI cuts its releases (the reusable homeboy-action release workflow, `Extra-Chill/homeboy-action/.github/workflows/release.yml`) declares it in `homeboy.json`:

```json
{ "release": { "owner": "ci" } }
```

`release.owner` defaults to `local`, the existing behaviour. With `"ci"`, `homeboy release <component>` (including `--dry-run` and `--project` batch selection) builds no step plan, dispatches no preflight gate, records no readiness operation, and creates no commit, tag, or GitHub Release. It reads local git state only (no fetch) and exits `0` with:

- `status: "ci_owned"` and `skipped_reason: "release-owned-by-ci"`
- `tag`: the latest local release tag
- `ci_release`: `owner`, `latest_tag`, `latest_tag_commit`, `head_commit`, `head_released` (whether the latest tag points at HEAD), `ci_release_url`, `next_action` (for example `gh run list --repo owner/repo --limit 5`), and `ci_caller_marker`
- with `--dry-run`, `commit_plan` next to `ci_release` (see below), and `bump_type`, `releasable_commits`, and `new_version` taken from it

Batch summaries count these components under `ci_owned`. They are not counted as skipped or failed, so a batch made up only of CI-owned components exits `0`.

The CI caller still releases. Homeboy treats the invocation as the CI release caller when:

1. `HOMEBOY_RELEASE_CALLER=ci` is set. This is the explicit marker for any CI system. `HOMEBOY_RELEASE_CALLER=local` forces the deferral even inside CI.
2. Otherwise, `GITHUB_ACTIONS=true` is set. GitHub sets it on every Actions job, including the homeboy-action reusable release workflow, so that workflow needs no change.

`--recover` and `--package-only` are explicit repairs of existing release state and are never deferred.

### Idempotent retry

Publish steps are designed to be idempotent:

- **GitHub releases**: If tag exists, assets are updated via `--clobber`
- **Homebrew**: The generated formula is republished from the GitHub Release assets

This allows safe retry after `partial_success` without manual cleanup.

## Related

- [component](component.md)
- [extension](extension.md)
