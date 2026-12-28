# `homeboy deploy`

## Synopsis

```sh
homeboy deploy [<project_id>|<component_id>] [<component_ids...>] [-p|--project <id>] [-c|--component <id>]... [--all] [--outdated|--behind-upstream] [--head|--ref <git-ref-or-sha>] [--release-set <path>] [--emit-release-set <path>] [--check] [--dry-run] [--package-only] [--confirm-dangerous] [--json '<spec>']
# If no component IDs are provided, you must use --all, --outdated, --behind-upstream, or --check.
```

Deploy targets one project per invocation. Run separate invocations for separate projects.

## Arguments and flags

- `project_id`: project ID
- `<component_ids...>` (optional): component IDs to deploy (positional, trailing)

Options:

- `-c`, `--component`: component ID to deploy (can be repeated, alternative to positional)
- `-p`, `--project`: explicit project ID; takes precedence over positional project/component detection
- `--all`: deploy all configured components
- `--outdated`: deploy only outdated components. With `--ref <sha>`, build the requested tree once per component in the shared checkout and compare remote versions and receipt content digests; missing receipts fall back to comparing the built package directly with the installed tree so interrupted applies heal. No last-deployed SHA is needed.
  - Determined from the first version target for each component.
- `--behind-upstream`: deploy only components whose local checkout is behind upstream. Conflicts with `--outdated`.
- `--check`: check component status without building or deploying. A valid deploy receipt matching the installed remote version is checked first, without downloading a release asset; otherwise the release-asset comparison remains the fallback.
- Exact-ref deploys converge each component's declared extensions to the running Homeboy release before dependency hydration and build. When the Homeboy Action supplies `HOMEBOY_DEPLOY_PROVISIONED_EXTENSION_REF`, already installed extensions with that recorded pin are kept. Missing extensions still come from the running Homeboy release.
- `--verify`: after deployment, receipt-check exactly the components successfully deployed by this invocation. It does not audit unchanged components. Use `--check` separately for a full project audit.
  - Shows all components for the project with version comparison status.
  - Combines with `--outdated` or component IDs to filter results.
- `--dry-run`: preview without uploading or installing. Exact-ref `--outdated` previews prepare packages for content comparison; project-wide latest-release previews export the published packages.
- `--confirm-dangerous`: confirm real deploys that use dangerous modes such as `--head`, `--ref`, or `--force`
- `--force`: deploy even with uncommitted changes
- `--json`: JSON input spec for bulk operations (`{"component_ids": ["component-id", ...]}`)
- `--keep-deps`: keep build dependencies and skip post-deploy cleanup.
- `--version <version>`: select the published release for that version and verify the package version where configured. A selected release asset must verify; Homeboy does not fall back to files in `build/`. If the component has no release-asset route, Homeboy builds from the exact version tag in an isolated checkout. Use `--tagged` to explicitly build that tag instead of using the published asset, or `--ref` to select another exact source while keeping the version assertion.
- `--no-pull`: skip the automatic pull before deploy.
- `--head`: deploy the current branch `HEAD` instead of the latest tag.
- `--ref <git-ref-or-sha>`: resolve a commit from each component's declared Git repository and deploy that exact immutable tree. The configured checkout's current branch and `HEAD` do not affect resolution.
- `--tagged`: force tag-based deploy and ignore reusable build artifacts.
- `--target <server|provider>`: select which deliverable a dual-deliverable component deploys. See [Dual-deliverable components](#dual-deliverable-components).

Real deploys with `--head`, `--ref`, or `--force` require `--confirm-dangerous`. Preview and status commands (`--dry-run` or `--check`) do not require `--confirm-dangerous`.

`--ref` is an explicit source selector and conflicts with `--head`, `--tagged`, `--behind-upstream`, and `--check`. It combines with `--outdated` and an independent `--version` assertion. Without `--ref`, release and `--head` selection behave as before. File sources and `deploy_strategy: "git"` or `"command"` are rejected because those strategies cannot package and upload the selected Git tree.

Homeboy resolves `<git-ref-or-sha>^{commit}` in the repository containing the declared component `local_path`. If that checkout lacks the object, it fetches only the requested SHA or a single matching named ref through the checkout's configured Git remote, using the existing Git transport and credential policy. It pins the full commit SHA and uses a detached temporary worktree for local build and packaging without changing the configured checkout's branch, index, or worktree. Missing, non-commit, ambiguous, and unauthenticated refs fail before build or remote mutation. A dry run may add the resolved object to the local Git object database. Without `--outdated`, it does not build, deploy, or create a worktree.

Components can declare `deploy_together` in their component config. When any selected component belongs to a deploy-together group, Homeboy requires the full group in the same deploy plan and fails before build/upload if only part of the group was selected. Use explicit component IDs for the whole group or `--all` for the project.

Bulk JSON input uses `component_ids` (snake_case):

```json
{ "component_ids": ["component-a", "component-b"] }
```

Positional and flag component IDs can be mixed; both are merged into the deployment list.

If no component IDs are provided and none of `--all`, `--outdated`, `--behind-upstream`, or `--check` is set, Homeboy returns an error. If `--outdated` finds no matching components, Homeboy succeeds with an empty shipping selection. A [release-sourced preview](#monorepo-components-from-release-assets) can still return `current` package rows.

## JSON output

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is `data`.

```json
{
  "command": "deploy.run",
  "project_id": "<project_id>",
  "all": false,
  "outdated": false,
  "behind_upstream": false,
  "check": false,
  "dry_run": false,
  "force": false,
  "results": [
    {
      "id": "<component_id>",
      "status": "deployed|applied_unverified|deferred|failed|skipped|planned|current|checked",
      "deploy_reason": "explicitly_selected|all_selected|version_mismatch|unknown_local_version|unknown_remote_version",
      "component_status": "up_to_date|version_up_to_date_content_unverified|needs_update|behind_remote|behind_upstream|source_stale|remote_modified|missing|mixed_drift|unknown",
      "local_version": "<v>|null",
      "remote_version": "<v>|null",
      "previous_version": "<v>|null",
      "changes": [
        { "version": "0.174.0", "type": "Added", "text": "classify TicketWeb venues as actionable extractor work" },
        { "version": "0.173.1", "type": "Fixed", "text": "reject tracker emails in venue contact parser" }
      ],
      "error": "<string>|null",
      "artifact_path": "<path>|null",
      "remote_path": "<path>|null",
      "build_exit_code": "<int>|null",
      "deploy_exit_code": "<int>|null",
      "release_state": {
        "commits_since_version": 5,
        "code_commits": 4,
        "docs_only_commits": 1,
        "has_uncommitted_changes": false,
        "baseline_ref": "v0.9.15"
      },
      "deployed_ref": "<tag-or-branch>|null",
      "requested_ref": "<operator-provided-ref>",
      "resolved_sha": "<full-commit-sha>",
      "source": "<declared-git-repository-or-configured-remote>",
      "resolution_mode": "local|remote_sha|remote_named_ref",
      "phase_timings": {
        "spans": [
          { "id": "build.built", "status": "ok", "duration_ms": 1234.5, "started_at": "<rfc3339>", "homeboy_version": "<v>" }
        ]
      }
    }
  ],
  "summary": { "total": 1, "succeeded": 0, "failed": 0, "skipped": 0 }
}
```

Layered deployment providers may include structured failure evidence in the
result:

```json
{
  "failure": {
    "stage": "remote_preflight",
    "code": "remote_checkout_dirty",
    "message": "The remote checkout has local changes."
  },
  "remediation": ["Inspect and clean the remote working tree."]
}
```

These optional, schema-validated fields remain under
`results[].deployment_provider`. Core also surfaces `failure.message` in the
result error and promotes `remediation` strings to envelope diagnostic hints.

Notes:

- `deploy_reason` is omitted when not applicable.
- `status: "applied_unverified"` means the apply completed, but Homeboy could not verify the applied tree. Treat it as terminal-no-retry for mutation, inspect the preserved deploy evidence, and reverify with `homeboy deploy <project> --check`.
- `component_status` is only present when using `--check` or `--check --dry-run`.
- `skip_reason` is set exactly when `status` is `skipped`, with `skip_detail` carrying the operator-facing cause (also repeated as a `skipped: ...` warning). `not_deployable` means an active attachment has no artifact or deploy strategy. `misconfigured` means the deploy configuration could not be resolved or standalone registry deploy settings were discarded. In the latter case the detail names the discarded fields and points to the project's `component_overrides`. `unavailable` means the source could not be reached right now. Bundled and retired components do not get result rows.
- Exit code: the run exits non-zero for a failed component, a `misconfigured` skip, or a result containing only `unavailable` skips after ignoring `not_deployable` rows. A plain `not_deployable` row does not fail the run, including when no deployable component is outdated. Other components can still deploy. When `--outdated` cannot resolve any deployable component, its `nothing was compared` diagnostic names the unresolved components, not informational skips.
- `artifact_path` normally describes the configured artifact. In exact-ref and project-wide latest-release `--outdated` previews it is the absolute path to the exported package, for both `planned` and non-shipping `current` results. Strategies without a package have no package path.
- `content_key`, when present, identifies the build cache entry. For preview packages that are not cacheable, it is the SHA-256 of the exported bytes instead.
- Deploy output does not include `build_command`. It records build/deploy exit codes, the artifact path used, and timing for local build work.
- `deployed_ref` is omitted when no tag or branch ref was deployed.
- `previous_version` is the version installed on the target before this deploy. A `deployed` result's `remote_version` reports the newly installed version, so `previous_version` is the only record of where the deploy started. It is `null` for a fresh install, when the installed version is unknown, and on results that neither deployed nor planned a deploy.
- `changes` is the deployment log: the changelog entries for versions in `(previous_version, local_version]`, newest first, each `{version, type, text}` where `type` is the Keep-a-Changelog subsection (`Added`, `Fixed`, ...; `Other` for bullets outside a subsection). It is set on `deployed` and dry-run `planned` results. For checkout builds, Homeboy reads the changelog with `git show <ref>` (or from the working tree if the ref does not resolve). For release-sourced components, it tries the selected ZIP first, then the component's changelog at the exact release tag. If the original checkout is available, Homeboy reads the tag there and fetches it if needed; otherwise it reads from the GitHub Contents API. Versions are compared semantically, so skipped releases are included and a `previous_version` with no section of its own still selects correctly. A fresh install or a deploy that does not move forward has an empty list. A missing changelog, an unreadable ref, or an unparseable version also leaves the list empty and adds a `deployment changes unavailable: ...` warning; it never fails the deploy. `homeboy release changelog show <id> --since <ver>` returns the same entries for a local changelog.
- For version-pinned artifact deploys, `warnings` record the selected candidate and why existing local output was not used. Release-resolution errors report candidate rejections in `details.artifact_candidates`.
- `requested_ref`, `resolved_sha`, `source`, and `resolution_mode` are persisted for `--ref` deploy evidence and omitted for other source modes. `build_provenance.built_from_ref` and `build_provenance.built_from_commit` carry the same identity.

Note: `build_exit_code`/`deploy_exit_code` are numbers when present (not strings).

### Phase timings

Deploys record `results[].phase_timings.spans` (also under
`projects[].results[]` for multi-project deploys): one span per step the
component ran, in execution order, with `duration_ms`. Steps that did not run
are omitted. Span ids:

- `source.materialize`, `source.verify`, `source.dependencies`, `source.package_inputs` — exact-ref (`--ref`) or isolated tag checkout, verification, dependency hydration, declared package inputs
- `build.built`, `build.cache` — elapsed time for a fresh local build or a content-keyed package cache hit, respectively. These spans also appear in `--outdated --dry-run` results when exact-ref package preparation runs. Plan-only dry runs do not build and omit these spans.
- `package` — archive manifest/hash
- `preflight.manifest` — remote content-manifest re-probe before the first write
- `transfer`, `install` — upload; then the single remote install script (extract/install command, permission fix, extension verify command, cleanup)
- `verify.version` — post-deploy remote version read
- `hooks` — component `post:deploy` hooks
- `project.hooks`, `project.smoke` — project-scoped `post:deploy:project` hooks and smoke check; they run once per deploy and are attributed to every applied component

Each step also prints a `[deploy] phase=<id> … duration_ms=<n>` status line on
stderr. Status lines are shown when stderr is a terminal; set `HOMEBOY_STATUS=1`
to show them in CI or when stderr is redirected.

### Component status values

When using `--check`, each component result includes a `component_status` field:

- `up_to_date`: local and remote versions match
- `version_up_to_date_content_unverified`: versions match, but content-manifest verification did not produce digest proof
- `needs_update`: local version ahead of remote (needs deployment)
- `behind_remote`: remote version ahead of local (local is behind)
- `behind_upstream`: local checkout is behind its upstream branch
- `source_stale`: deployed version matches, but the configured checkout is detached or stale against its default branch
- `unknown`: cannot determine status (missing version information)

Deployment health is compared independently from configured-source freshness. A newer remote release is `behind_remote`, never `needs_update`; check output retains source checkout warnings such as `configured_source_detached` and `configured_source_behind_upstream`.

### Release state

When using `--check`, each component result includes a `release_state` field that tracks unreleased changes:

- `commits_since_version`: number of commits since the last version tag
- `code_commits`: number of non-doc commits since the last version tag; omitted when zero
- `docs_only_commits`: number of docs-only commits since the last version tag; omitted when zero
- `has_uncommitted_changes`: whether there are uncommitted changes in the working directory
- `baseline_ref`: the tag or commit hash used as baseline for comparison

`baseline_ref`, `baseline_warning`, `code_commits`, and `docs_only_commits` are omitted when empty.

This helps identify components where `component_status` is `up_to_date` but work has been done since the current version baseline (`commits_since_version > 0`), indicating a release may be needed before deployment.

Exit code is `0` when `summary.failed == 0`, otherwise `1`.

## Exit code

- `0` when all selected component deploys succeed.
- `1` when any component deploy fails.

## Preview Before Deploying

Use `--dry-run` to see what would be deployed without executing:

```sh
homeboy deploy myproject --outdated --dry-run

# Monorepo: shared preflight, checkout, and remote connection; no SHA artifact
homeboy deploy myproject --ref "$SHA" --outdated --verify --confirm-dangerous

# Preview exact-ref selection (builds locally to compare content, no remote writes)
homeboy deploy myproject --ref "$SHA" --outdated --dry-run
homeboy deploy myproject --behind-upstream --dry-run
homeboy deploy myproject my-plugin --version 1.2.3 --tagged --dry-run
homeboy deploy myproject my-plugin --ref origin/reviewed-branch --dry-run
```

An exact-ref dry run without `--outdated` resolves the ref without checking out, creating a worktree, building, or uploading. When the configured checkout lacks the requested object, it may fetch that object through the declared remote. Each planned result reports the requested ref, resolved SHA, source, resolution mode, packaging plan, and remote destination.

With `--outdated`, Homeboy builds or restores the exact-ref packages before comparing them with the target. Preview results reference named copies under `deploy-preview` in the build cache (`HOMEBOY_BUILD_CACHE_DIR`, or the default build cache). These paths survive checkout and deploy cleanup. A subsequent deploy with the same build cache key restores the same package bytes while the cache entry is available.

To export packages against an empty target, use `homeboy deploy myproject --ref "$SHA" --outdated --dry-run --package-only`. This skips the install-override probe and release-layout precondition. Each planned row warns that the install route was not checked, so this preview is not evidence that the packages can be installed. `--package-only` requires `--ref`, `--outdated`, and `--dry-run` and cannot be combined with `--check` or `--emit-release-set`.

## Check Component Status

Use `--check` to view version status for all components without building or deploying:

```sh
# Check all components for a project
homeboy deploy myproject --check

# Check only outdated components
homeboy deploy myproject --check --outdated

# Check specific components
homeboy deploy myproject --check component-a component-b
```

To see detailed git changes (commits, diffs) before deploying, use the `changes` command:

```sh
# Show changes for all project components
homeboy release changes --project myproject

# Show changes with git diffs included
homeboy release changes --project myproject --git-diffs
```

## Shared remote paths

A project has one deploy owner per effective server path. Homeboy resolves relative
paths against the project base or managed path root before comparing them with
absolute paths. Comparison ignores redundant slashes, `.` segments, and trailing
slashes; it does not follow remote symlinks.

`--check` replaces the competing status rows with one `deploy.remote_path_collision`
diagnostic per path. The `remote_path_conflict` field identifies the server, path,
and every competing component ID and local checkout. Unrelated checks still run;
a targeted check reports only collisions involving a selected component. The check
exits nonzero when it finds a collision. Deploys refuse ambiguous ownership before
building or writing to the remote.

If two names intentionally refer to the same installation, declare the non-owning
name in the project's [`remote_path_aliases`](../reference/schemas/project-schema.md#fields).
Project-wide deploys and checks use only the canonical owner. An explicit check of
an alias checks its owner; to deploy, select the owner directly.

## Dual-deliverable components

A component can ship two things at once: a build artifact installed at a project's `remote_path`, and a target owned by a deployment provider it declares in its own `homeboy.json` (a Worker runtime, a hosted service, anything the provider owns).

Declaring a provider does not make it the exclusive owner of the component. Provider ownership is **project-owned**: the provider route is selected only when the project attachment supplies `components[].deployment_provider_input` (or the legacy project-level `components[].deployment_provider` override). A project that attaches such a component and configures only the server target still deploys the server deliverable normally.

Use `--target` to state the choice explicitly:

```bash
# Deploy the build artifact to this project's remote path, even if the
# project also configures the provider target.
homeboy deploy --project myproject --component my-component --target server

# Deploy through the component's declared deployment provider.
homeboy deploy --project myproject --component my-component --target provider
```

`--target provider` is never downgraded to the server route. If the provider requires target input the project has not configured, the deploy fails before planning and the error names both remedies: configure `deployment_provider_input`, or deploy the server deliverable with `--target server`.

Without `--target`, the route is inferred from project target configuration and reported on the result. A dual-deliverable component always carries a `deployment route:` warning naming the deliverable it deployed and the provider it did not, so the choice is visible in `--dry-run`, `--check`, and real deploy output alike.

## Command deploys

Use a command deploy when the host owns installation and Homeboy should not build or upload a package:

```json
{
  "deploy_strategy": "command",
  "command_deploy": { "apply": "sudo -n /usr/local/sbin/service-upgrade {{version}}" },
  "version_targets": [{ "file": "VERSION", "pattern": "(\\d+\\.\\d+\\.\\d+)" }]
}
```

Homeboy selects the latest release or `--version` and substitutes the selected version for `{{version}}`. It compares that version with `version_targets` under the project's effective `remote_path`, which can be absolute. `--check` and `--dry-run` never run `apply`. A GitHub-backed component can resolve from its release tag without a checkout; `--ref` and `--head` are not supported for applying a command deploy.

Homeboy runs `apply` once over SSH in the SSH user's default working directory. Exit `0` triggers a fresh version read: an installed version at least as new as the target is `deployed`, otherwise the result is `applied_unverified`. Exit `75` reports `deferred` without failing the run (counted in `summary.skipped`); a later `--outdated` run tries again if the host is still behind. Any other exit fails with stdout and stderr in the result. Successful deploys use the usual hooks, smoke checks, and deployment log.

## Checkout-less asset deploy

A component whose deploy source resolves to a GitHub Release asset does not need a local source checkout at all — resolution, artifact lookup, and `--outdated` comparison are all answerable from the component's GitHub repository.

**When it applies:**

- The project attachment's `local_path` is missing or does not point at an existing directory — the attachment may omit `local_path` entirely; checked-in project config is not required to carry an empty placeholder.
- The standalone component registry entry for that component ID has a GitHub `remote_url` (`homeboy component set <id> --remote-url https://github.com/<owner>/<repo>`).
- The repository has a matching GitHub Release that the configured credentials can read.

When those hold, `homeboy deploy` reads `homeboy.json` directly from the repository (the raw file at the latest release tag, falling back to the tag's source archive if that 404s) instead of requiring `discover_from_portable` to find it on disk. This is enough to resolve `remote_path`, `build_artifact`, `version_targets`, and every other portable field a checkout would otherwise supply — the component is deployed exactly like an ordinary release-asset deploy from there, and nothing about the deploy touches a working tree:

```sh
homeboy deploy myproject my-plugin --version 1.2.3 --dry-run
```

If GitHub release lookup fails, Homeboy names the component and repository and reports the underlying error rather than suggesting a checkout. An HTTP 404 when listing matching tag refs can mean the repository moved, was deleted, or is private and inaccessible to the token. For a private repository, use a token with `Contents: read` access to that repository. A readable repository without a matching release is reported separately.

**`--outdated` compares against the latest GitHub Release for the component.** Without a local `version_targets` file, version comparisons and deploys without `--version` use the highest stable SemVer among published releases tagged `<component-id>-v<version>`. Homeboy lists refs in that namespace and checks release metadata in descending version order, skipping unpublished tags, drafts, and prereleases. If no scoped release qualifies, Homeboy falls back to GitHub's repository-level latest release only if it has a bare `v<version>` tag. No source checkout is needed.

**This works project-wide, not just for one named component.** `--outdated`, `--all`, and `homeboy project show` readiness all honor the same eligibility as a single named-component deploy — a project whose attachments all omit `local_path` is not blocked from a project-wide catch-up deploy, and `project show` does not list those components as deploy blockers, as long as each has a GitHub-backed standalone registry entry.

**What still requires a checkout:**

- `--head`, `--tagged`, and `--ref` all name a specific source ref, and there is no working tree to resolve one from. Homeboy refuses these early with an actionable message (`component X has no local checkout; --head, --tagged, and --ref require one`) rather than degrading into a vaguer git error.
- A non-GitHub `remote_url` (or none at all). Without an eligible standalone entry, resolution reports the missing local checkout as before.
- `deploy_strategy: "git"` and `deploy_strategy: "file"` components, which deploy from the checkout itself by design.
- Every local-build safety guard (uncommitted changes, source freshness, unreleased-commit gaps) still applies to any component that *does* build locally — checkout-less resolution only ever exempts a component that already resolves to a release asset.

## Monorepo components from release assets

A project can install its checked-out components from their own published releases instead of building the checkout. Declare it in the project config so unattended runs need no extra flags:

```json
{ "deploy_source": "release" }
```

For each artifact component (not `deploy_strategy: "git"`, `"file"`, or `"command"`), a default deploy then treats the component as a [checkout-less asset deploy](#checkout-less-asset-deploy) from its repository — the component's `remote_url`, or the checkout's `origin` when that is a GitHub URL. Homeboy resolves the newest stable `<component-id>-vX.Y.Z` release, installs that release's `<build_artifact filename>` (for example `extrachill-users-v0.88.0` / `extrachill-users.zip`), and reports `deployed_ref` as the release tag and `changes` from the release changelog. A component without a GitHub repository fails before any build or remote change.

`--outdated` compares the latest release version with the installed version, so a component with commits on its default branch but no newer release is current. `--version <v>` selects that component's release for `v`.

For an unpinned project-wide preview, `homeboy deploy <project> --outdated --dry-run` exports verified release ZIPs for the project's deployable artifact components, even if none need to ship. `planned` rows show what would ship; `current` rows are preview-only, with the version comparison reason in `warnings`. Each carries the local `artifact_path` under the build cache's `deploy-preview` directory and the ZIP's SHA-256 as `content_key`. If the installed version is newer than the latest stable release, Homeboy uses the installed version's published package rather than previewing a downgrade. If a release package cannot be resolved, Homeboy reports that component as `failed` with `error_code` and the full diagnostic in `warnings`, without falling back to a checkout build. Other components still get preview rows and can deploy in a live `--outdated` run. The command exits non-zero and retains the per-component results. `--emit-release-set` refuses to pin a partial plan, and `--release-set` refuses to deploy if any pin cannot be resolved.

Both `planned` and `current` rows count toward `summary.total`, but neither counts as a successful deploy or a resolution skip. An all-current preview exits zero. A real `--outdated` deploy and `--emit-release-set` still select only components that would ship. Git and file deploy strategies do not produce release ZIPs.

An explicit source selector overrides the project default: `--ref <git-ref-or-sha>` (and `--head` / `--tagged`) selects checkout source. Prepared-artifact deploys and release-set entries that pin a Git ref keep their explicit sources. Release-set entries that pin an asset use that release, not the latest release or a checkout build.

### Deploy external and monorepo components together

In a project with `"deploy_source": "release"`, attach monorepo components by their local paths and add external components as [checkout-less asset deploys](#checkout-less-asset-deploy), with a GitHub `remote_url` in each external component's standalone registration. `homeboy deploy <project> --outdated` compares both kinds against their installed versions and deploys the selected releases in one run.

To review the changes first, write one JSON plan result and one release-set manifest for all selected components, then apply that exact set:

```sh
homeboy deploy myproject --outdated --dry-run --output plan.json --emit-release-set release-set.json
homeboy deploy myproject --release-set release-set.json --confirm-dangerous --output deploy-result.json
```

The manifest pins only components selected for deployment, not components already current. Every selected component must use a release asset to be included in the manifest.

## Apply order

Homeboy orders a multi-component deploy so providers ship before their consumers. If no declared dependency matches another component in the deploy, Homeboy keeps the planned order and logs why.

Dependencies come from two sources, merged:

- **Project attachment** `components[].depends_on`: component ids, local directory names, or remote directory names.
- **Extension inference** `deploy.dependency_inference` in the extension manifest. Each rule names a component-relative file (`{{id}}` and `{{dir_name}}` templates) and a regex whose first capture group is a separator-delimited list (`separator`, default `,`). The bundled WordPress extension reads the plugin header's `Requires Plugins:` line. Homeboy reads the rule's file from the selected ZIP when available and falls back to the checkout when it cannot read a rule file from the ZIP.

A dependency that is not part of the current deploy is ignored. A dependency cycle fails the deploy before the first remote write.

## Archive installs and release isolation

Extensions can declare `deploy.archive_install` policies. These install a
packaged archive by atomically exchanging the live directory and then
running an optional inline `after_switch_command`, such as the WordPress
PHP-FPM opcache refresh.

A policy can opt in to a `release_layout`. Each deploy then lands in its
own versioned directory under `<parent>/.homeboy-releases/<slug>/`, and the
target becomes a relative symlink flipped by a single `rename(2)`:

- A request that pins the resolved release directory can finish on the old
  release after a symlink flip.
- The first layout deploy over a real directory migrates it with an atomic
  exchange and keeps the old tree as the previous release.
- Garbage collection keeps the active release, the 2 most recent previous
  releases, and anything deactivated in the last 15 minutes (all
  configurable). It is best-effort and never fails a deploy.

For consecutive release-layout archive installs in the ordered plan,
Homeboy stages and verifies every new release directory before changing any
live link in that batch. A staging failure leaves all of its live links
unchanged. Otherwise one remote script activates the releases back-to-back,
then runs their existing `after_switch_command` hooks (including PHP-FPM
opcache refresh). Non-layout deploy strategies retain their place in the
ordered plan and separate release batches.

The batch is not a transaction: a failed flip stops later flips but does not
roll back earlier ones, and an in-flight request can still straddle two flips.

An extension can declare a read-only `direct_install_probe_command`. Homeboy
runs it on the target before choosing the install route or grouping release
batches. Exit 0 selects a direct directory install, without the release layout
or `after_switch_command`. Any other exit preserves the selected policy.
An extension can restrict a layout with `release_layout.requires_component_setting`:
only JSON `true` in the component's settings for that extension selects it.
That explicit opt-in takes precedence over the direct-install probe.

An extension `precondition_command` decides whether the selected layout is safe
on the target. When the precondition fails, or the layout cannot be used, the
component deploy fails closed: it never falls back to the in-place exchange,
the live target is left untouched, the staged release is discarded, and the
error carries the reason:

```text
ERROR: release layout precondition failed (exit 1); …/wp-content/plugins/my-plugin is unchanged: release precondition: /run/php/php8.4-fpm.sock: revalidate_path=off …
```

`--dry-run` without `--package-only` reports the selected archive install route and runs the same
release-layout precondition when applicable. A failed precondition reports the
component, project, and command output. These checks do not stage or publish an
archive; the WordPress precondition creates and removes its temporary PHP worker
when testing FPM.

The bundled WordPress extension enables the layout for plugins and leaves
themes in place by default. For plugins and non-opted-in themes on a WordPress
Studio site, it selects a direct directory install without FPM cache refresh
when the target's site has
`wp-content/mu-plugins/99-studio-loader.php`, no PHP-FPM socket is detected (even
an unwritable one keeps the default policy), and `HOMEBOY_PHP_FPM_SOCKET` is
unset. This does not require a project `cli_path`.

To opt a theme into the plugin release layout, set this in its component
`homeboy.json`:

```json
{
  "extensions": {
    "wordpress": {
      "settings": { "theme_pins_release_directory": true }
    }
  }
}
```

Set this only when the shipped theme pins its PHP paths for the whole request:
at the start of `functions.php`, filter `template_directory` and
`stylesheet_directory` to their resolved directories (`__DIR__` for a standalone
theme), then call `wp_set_template_globals()`. Subsequent PHP includes must use
pinned paths. Homeboy trusts this declaration; it does not inspect the theme.
Opted-in themes use the same precondition, inline refresh, retention, and batch
activation as plugins, with no Studio bypass or in-place fallback. The first
layout deploy over a real directory migrates it to a symlink; requests already
in flight during that one-time exchange can still mix releases.

Its precondition asks every PHP-FPM socket over FastCGI whether opcache is
disabled or `opcache.revalidate_path` is on, and fails closed otherwise. To
enable release isolation on a WordPress server, set this in every FPM pool
and reload FPM:

```ini
opcache.revalidate_path=1
```

Version probes, header verification, content manifests, permission and
ownership fixes, and post:deploy hooks all operate through the symlink on
the active release. See [release isolation](../development/deploy-inline-cache-refresh.md)
for the full design and residual limits.

### Cleaning up archive backups

If Homeboy cannot remove a replaced tree, it reports the leftover path in the
component's `warnings`. Cleanup runs as the deploy user and does not affect
installation or version verification. A verified deploy reports the installed
version even if backup cleanup failed.

For in-place installs, the fallback backup is adjacent to the target as
`<target>.homeboy-bak.<pid>`; after an atomic exchange the old tree is
inside an adjacent `.homeboy-install.*` staging directory. Homeboy attempts
to remove only the paths created by the current install. To list leftovers
for review on the deploy host, set `target` to the absolute component path
(without a trailing slash) and run:

```sh
find "${target%/*}" -mindepth 1 -maxdepth 1 \
  \( -name "${target##*/}.homeboy-bak.*" -o -name '.homeboy-install.*' \) -print
```

Staging directories can belong to any component in that parent directory.
Confirm no deploy is using the path and that it isn't needed for recovery,
then have a server administrator prune the exact path (for example,
`sudo rm -rf -- '/absolute/path/from/the/warning'`). Do not prune by wildcard.

## Post-Deploy Hooks

After a successful deploy, Homeboy runs `post:deploy` hooks remotely via SSH on the deployment target. Hooks are resolved from extensions and components (see [hooks](../architecture/hooks.md)).

Hooks are non-fatal: a failing hook never fails the deploy. Each hook's outcome is recorded on the component result instead, so it is always auditable:

```json
"post_deploy_hooks": [
  { "command": "php -r '...' # opcache …", "success": true, "exit_code": 0,
    "output": "opcache: /run/php/php8.4-fpm.sock: invalidated 42 file(s)" }
]
```

`command` is the first line of the hook (truncated), and `output` is the tail of combined stdout and stderr (bounded). A failed hook also adds a `post:deploy hook failed (exit N): …` entry to `warnings`.

Template variables available:

| Variable | Description |
|----------|-------------|
| `{{component_id}}` | The component ID |
| `{{install_dir}}` | Remote install directory |
| `{{base_path}}` | Project base path on the remote server |

### Extension-level hooks

Extensions like WordPress define `post:deploy` hooks in their manifest. These run for every component using that extension:

```json
{
  "hooks": {
    "post:deploy": [
      "wp plugin is-installed {{component_id}} --path={{base_path}} --allow-root 2>/dev/null && wp plugin activate {{component_id}} --path={{base_path}} --allow-root 2>/dev/null || true",
      "wp cache flush --path={{base_path}} --allow-root 2>/dev/null || true"
    ]
  }
}
```

### Project-level hooks

A project can declare `post:deploy` in its own `hooks` map. These apply to every component deployed to that project, between extension hooks and component hooks:

```json
{
  "hooks": {
    "post:deploy": ["wp cache flush --path={{base_path}} --allow-root"]
  }
}
```

### Component-level hooks

Components can add their own `post:deploy` hooks for custom automation:

```json
{
  "hooks": {
    "post:deploy": ["systemctl restart my-service"]
  }
}
```

Extension hooks run first, then project hooks, then component hooks. All `post:deploy` hooks are non-fatal — failures are logged but do not affect the deploy result.

### Project-scoped hooks: `post:deploy:project`

`post:deploy` above runs once **per component**. For a step that only needs to run once per deploy invocation regardless of how many components deployed — the canonical case being a site-wide page-cache purge — declare `post:deploy:project` on the project instead:

```json
{
  "id": "extrachill-site",
  "hooks": {
    "post:deploy:project": [
      "wp extrachill-cache purge --all --path={{base_path}} --allow-root"
    ]
  }
}
```

This runs once, after the last component in the deploy, only when at least one component actually deployed. It is declared only on the project — extensions and components cannot contribute to it, unlike `post:deploy`. See [hooks](../architecture/hooks.md#deploy-target-scoped-hooks-post-deployproject) for the full rationale and template variables.

## Related

- [build](build.md)
- [release](release.md)
- [component](component.md)
- [hooks](../architecture/hooks.md)
## Release Sets

`homeboy deploy --project <project> --release-set <path> --dry-run` validates a caller-supplied `homeboy/release-set/v1` manifest before deployment planning. The proof checks registered component membership. Source-ref entries require clean Git checkouts and use the same exact-ref resolver as deploy. Asset entries verify the published asset against the pin instead. Failed preflight performs no release or deploy action. See `docs/reference/release-set-manifest.md` for the generic contract and sample.

`homeboy deploy <project> --outdated --dry-run --emit-release-set <path>` pins the planned selection — each component's release tag, version, and asset SHA-256 — as a release-set manifest. Deploying it with `--release-set <path>` deploys exactly that set and refuses before touching the remote if any asset no longer matches, so a release published between plan and deploy cannot ship ungated.

## Recover ambiguous provider effects

Terminalize one ambiguous effect without invoking its provider again.

A provider effect becomes ambiguous when Homeboy cannot tell whether the
provider applied it — for example, when the process that requested it stopped
before recording the outcome. Retrying the provider could apply the effect a
second time. `reconcile` resolves the ambiguity from evidence instead: given
authoritative proof of what the provider actually did, it records that result
as the effect's terminal state, and never calls the provider again.

```sh
homeboy deploy recover-effects \
  --effect-id <EFFECT_ID> \
  --request-digest <REQUEST_DIGEST> \
  --recovery-fence <RECOVERY_FENCE> \
  --terminal-result '{"exit_code":0,"evidence":{}}' \
  --authoritative-evidence '<JSON>' \
  --apply
```

Arguments:

- `--effect-id` — canonical control-plane effect ID
- `--request-digest` — immutable digest from the original provider-effect
  request; binds the reconciliation to the exact request that became ambiguous
- `--recovery-fence` — recovery lease fence observed with the ambiguous
  effect; a reconciliation under a stale fence is rejected
- `--terminal-result` — terminal provider result JSON
- `--authoritative-evidence` — provider evidence JSON proving that result

Without `--apply` the command reports the plan only and never mutates;
`--dry-run` requests that default explicitly.

## Deploy reports

`homeboy deploy report` turns one or more deploy results into a single
deploy-completion notification. Use it when a run deploys in several
invocations (for example external components and a monorepo), each writing its
own result file.

```sh
homeboy deploy report \
  --from external-deploy/operations-1.json monorepo-deploy/operations-1.json \
  --subject example.com --run-url "$RUN_URL" \
  --notification-transport webhook.embed --notification-route deploys
```

Arguments:

- `--from <FILE>...` — deploy result files: the JSON envelope `homeboy deploy`
  writes, or its `data` object. Single- and multi-project results are both read.
- `--subject` — what was deployed to, named in the title. Defaults to the
  project IDs.
- `--run-url` — link to the run. It travels as the notification payload's
  primary link.
- `--workflow-failed` — the surrounding workflow failed. With no failed deploy,
  the report says so instead of reporting a deploy failure.
- `--budget` — character budget for the body (default 4000, which fits a
  4096-character embed description).
- `--dry-run` — render the report without delivering it.

The outcome class (`data.report.status`) is also the notification `--status`:

| Status | Title | When |
|--------|-------|------|
| `deployed` | `Deployed to <subject>` | something deployed and nothing failed |
| `dry_run` | `Deploy planned (dry run) - <subject>` | results are `planned` |
| `nothing_deployed` | `Nothing deployed - N component(s) misconfigured` | nothing deployed or planned, with actionable skips (excludes `not_deployable`) |
| `failed` | `Deploy failed - <subject>` | a result `failed`/`applied_unverified`, or an envelope has `success: false` |
| `misconfigured` | `N component(s) misconfigured for deploy - <subject>` | `--workflow-failed` with actionable skips |
| `workflow_failed` | `Deploy OK, workflow failed - <subject>` | `--workflow-failed` with clean deploys |
| `setup_failed` | `Deploy did not run: setup failed - <subject>` | `--workflow-failed` with no result files |
| `no_op` | — | nothing deployed, planned, actionable, or failed; nothing is sent |

The body holds a `- <id> <previous_version> → <local_version>` line for each
deployed result (`-> <version>` when there is no previous version). A clean
`deployed` report adds a `**Deployment log**` section: one `• <text> (<component>)`
bullet per entry in each result's `changes`, in deploy order, with exact
duplicates dropped. Bullets that do not fit the budget are summarised as
`+N more (see run)`. Skipped components are listed last under
`Not attempted (N) - deploy config needs fixing:` as `- [<project>] <id>: <warnings>`.

The report is delivered through the run's notification transport. The exit code
is 0 when delivered, when there is nothing to report, or with `--dry-run`, and 1
otherwise. The `webhook` extension's `webhook.embed` transport posts it to a
generic JSON webhook as a Discord-compatible embed; the webhook URL comes from
the environment, never the route. See `extensions/webhook/README.md`.
