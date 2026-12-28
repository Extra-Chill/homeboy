# `homeboy component deps`

Manage component dependencies.

## Synopsis

```sh
homeboy component deps <COMMAND>
```

## Subcommands

- `status` — inspect dependency constraints and locked package versions
- `install` — install dependencies through detected providers
- `hydrate [component] [--path <path>]` — prepare a checkout's dependencies, restoring from the lockfile-keyed output cache when possible
- `update` — update one package through its dependency provider
- `stack status` — list declared dependency stack edges
- `stack plan <upstream>` — plan downstream updates for a merged upstream component or repo
- `stack apply <upstream> [--to <constraint>] [--dry-run]` — run declared update, post-update, and test commands in dependency order
- `stack outdated [component]` — report declared edges against each source's newest release
- `stack refresh [component] [--path <path>] [--dry-run] [--no-install]` — roll declared edges forward to each source's newest release

## Preparing a dev worktree (`hydrate`)

`homeboy component deps hydrate [component] --path <worktree>` is the way to
give a fresh Git worktree its dependencies. It runs the same declared
hydration pipeline Cook uses for Lab workspaces:

- when the provider's lockfile-keyed output cache matches, the declared
  outputs (`node_modules/`, `vendor/`) are copied into the worktree as real
  directories;
- otherwise the provider install runs and its outputs are saved to the cache,
  so the next worktree of the same lockfile restores instead of reinstalling.

The JSON output reports each provider's `result` (`restored_from_cache`,
`installed`, or `already_ready`) and the total `elapsed_ms`; `--human` prints
the same as a short summary. A failed provider install is a command error.

Do not symlink `node_modules/` or `vendor/` from another checkout: the linked
install follows that checkout's lockfile, not this worktree's, and can drift
from it — producing failures (for example unresolved imports) that a real
install does not have.

## Dependency Stacks

Components can declare deterministic downstream propagation edges in `homeboy.json`:

```json
{
  "dependency_stack": [
    {
      "upstream": "example-org/html-to-blocks-converter",
      "downstream": "block-format-bridge",
      "package": "example-org/html-to-blocks-converter",
      "post_update": ["composer build"],
      "test": ["homeboy review test --path . --extension wordpress"]
    },
    {
      "upstream": "block-format-bridge",
      "downstream": "static-site-importer",
      "package": "example-org/block-format-bridge",
      "update": "composer update example-org/block-format-bridge --with-dependencies --no-interaction",
      "test": ["homeboy review test --path . --extension wordpress"]
    }
  ]
}
```

When `update` is omitted, Homeboy uses:

```sh
homeboy component deps update <package> --path <downstream path>
```

Pass `--to <constraint>` to `stack apply` when the default provider-backed update should set a new manifest constraint:

```sh
homeboy component deps stack apply extrachill-components --to ^0.5.2
```

Custom `dependency_stack[].update` commands are executed as declared; include any constraint handling directly in the custom command when overriding the default provider-backed update.

### Checking declared edges against released versions (`stack outdated`)

An edge can declare a remote release `source` so the downstream resolves its
upstream's newest release without the upstream being registered locally:

```json
{
  "dependency_stack": [
    {
      "upstream": "example-org/html-to-blocks-converter",
      "downstream": "block-format-bridge",
      "package": "example-org/html-to-blocks-converter",
      "source": {
        "repo": "git@github.com:example-org/components.git",
        "prefix": "html-to-blocks-converter"
      }
    }
  ]
}
```

`homeboy component deps stack outdated` runs from the downstream checkout and reports
each edge where this component is the `downstream` as `current`, `behind`, or
`unresolvable`. An edge that cannot be checked never reads as current. The
exit status gates on the result: `0` when every edge is current, `1` when at
least one edge is behind, `2` when at least one edge is unresolvable and none
are behind.

### Plain version pins

Use `lock.kind: "version-file"` on the same edge to track a tool pinned in a
text file, without a dependency provider or package manager:

```json
{
  "dependency_stack": [
    {
      "upstream": "roadie",
      "downstream": "wp-coding-agents",
      "package": "@extrachill/roadie",
      "source": { "github_release": "Extra-Chill/roadie" },
      "lock": { "kind": "version-file", "path": "bridges/roadie/roadie-version" }
    },
    {
      "upstream": "pi",
      "downstream": "wp-coding-agents",
      "package": "@earendil-works/pi-coding-agent",
      "source": { "npm": "@earendil-works/pi-coding-agent" },
      "lock": { "kind": "version-file", "path": "bridges/roadie/pi-version" },
      "policy": { "max": "same-major" }
    }
  ]
}
```

The locked version is the trimmed file contents. Refresh writes the resolved
version plus a trailing newline, and skips update commands, rebuilds,
post-update commands, installs, and package-manager steps for these edges.
Paths must stay inside the downstream checkout. Dry runs do not write.

Declare exactly one source: existing `{ "repo": "...", "prefix": "..." }`
Git tag sources remain unchanged. `github_release` selects the newest stable
semver from non-draft, non-prerelease GitHub releases. Without `prefix`, the
release tag is `<semver>` or `v<semver>`. To track a component in a monorepo,
use `{ "github_release": "Extra-Chill/data-machine", "prefix": "data-machine" }`:
only tags of the form `data-machine-v<semver>` are eligible, and Homeboy scans
past the first page within GitHub's 1,000-release listing window. `npm` reads the
package registry's `dist-tags.latest`. Resolution uses the existing 30-second
timeout. HTTP failures or invalid responses are `unresolvable`, not `current`.

`policy.max: "same-major"` reports a newer major as `held`, with a reason,
rather than silently upgrading or hiding it behind an older allowed release.
Refresh leaves held pins untouched. Held edges count as unresolvable for the
existing exit-code convention (2 unless a higher-priority behind/failed edge
sets exit 1). GitHub breaking verdicts inspect the commits between release
tags; incomplete or unavailable comparisons yield `null` (treated as breaking).
For npm, major and 0.x minor changes are breaking; otherwise the verdict is
`null` because a registry version alone does not establish a commit range.

For `repo` and `github_release` edges, set
`"policy": { "breaking": "commit-markers" }` to opt out of treating a 0.x minor
bump alone as breaking. Omit `breaking` or set it to `"semver"` to keep the
default boundary rules. `max` and `breaking` are independent; unknown breaking
policies are config errors. npm ignores `policy.breaking` because it has no
commit range.

### Rolling edges forward (`stack refresh`)

`homeboy component deps stack refresh` is the verb a scheduled CI job calls from the
downstream checkout (or with `--path`). It runs the same evaluation as
`stack outdated`, then applies each `behind` edge through the edge's existing
update path — the same step `stack apply` runs: the edge's `update` command if
set, otherwise the provider-backed default update with `--to <newest>`, then
install/lockfile refresh unless `--no-install`, then `post_update`. It does
not commit, push, or open PRs; landing the change belongs to the release plan
and to CI automation.

Each edge reports `from`, `to`, a `state` (`updated`, `current`,
`unresolvable`, `failed`), and a `breaking` verdict (`true`, `false`, or
`null`) with `breaking_reasons`. A range is breaking when:

- the major version changes;
- the major is 0 and the minor changes (unless a `repo` or `github_release`
  edge uses `policy.breaking: "commit-markers"`);
- a commit in the release range carries a conventional breaking marker
  (`type!:` / `type(scope)!:` subject, or a `BREAKING CHANGE` /
  `BREAKING-CHANGE` footer), or, for a `repo` source, the target annotated
  tag's notes carry such a marker.

When the range cannot be inspected (for example the locked version was never
released under the source's tag namespace), the verdict is `null` with a
reason, and callers must treat `null` as breaking. The JSON output carries a
top-level `breaking` that is true when any updated edge is breaking or `null`.

`--dry-run` prints the plan (including the breaking verdicts, which are
read-only) and changes nothing. Exit status: `0` when nothing is behind or
everything behind updated cleanly, `1` when at least one edge failed to
update, `2` when at least one edge was unresolvable and none failed.

## Provider Boundary

`homeboy component deps` is provider-backed. Core resolves dependency providers from the
component/workspace, then calls a generic adapter contract for status, package
matching, updates, and installs. Composer, npm/pnpm, component scripts, and
extension-backed providers are implementation details behind that boundary.

### Declarative dependency manifest (`deps` in `homeboy.json`)

A repo declares how its dependencies install, update, and report status under
a top-level `deps` object in its `homeboy.json` — the one repo-level config
file. There is no side-file manifest; a checkout still carrying the retired
side file gets a hard error pointing at `homeboy.json`.

```json
{
  "id": "my-component",
  "deps": {
    "provider": "composer",
    "dependency_identities": ["example-org/my-component"],
    "packages": [
      {
        "name": "example-org/library",
        "manifest_section": "require",
        "constraint": "^1.0",
        "locked_version": "1.2.3"
      }
    ],
    "commands": {
      "install": { "argv": ["composer", "install", "--no-interaction"] },
      "update": { "argv": ["composer", "update", "{package}", "{constraint}"] },
      "reusable": { "argv": ["composer", "check-platform-reqs"] }
    },
    "outputs": [{ "path": "vendor", "kind": "directory" }]
  }
}
```

- `provider` (required) labels the package manager in results.
- `commands.install`/`update`/`reusable` declare argv-form commands with an
  optional `cwd` (relative to the workspace) and `success_exit_codes`.
  `{package}` and `{constraint}` expand in `update` argv entries.
- `outputs` list workspace-relative paths (`path`, `file`, or `directory`
  kinds) that a successful install must materialize.
- `packages` and `dependency_identities` make status and stack resolution
  declarative.

Provider resolution order: the `deps` declaration in `homeboy.json` (either
the declarative manifest above or a full dependency adapter manifest carrying
the `homeboy-extension/dependency-adapter-manifest/v1` schema), then installed
dependency adapters, then the component's `scripts.deps`, then extension deps
providers.

Callers should use `homeboy component deps status`, `homeboy component deps install`, `homeboy component deps
update`, or `homeboy component setup` instead of scripting package-manager
literals directly. New ecosystems should add or move provider adapters without
changing dependency command orchestration.

### Hydration readiness

An adapter's upward selection binds installation and reusable-state checks to
the nearest directory containing its declared selection signal. Package
identity and package updates retain the requested project scope. Install outputs
are relative to the install command's directory, consistently on the controller
and in the portable Lab plan.

Hydration reuses dependencies only when the provider's reusable-state check
passes and all declared outputs are ready. Otherwise it runs the declared
installer and validates its outputs before reporting success. Directory outputs
must contain an entry; an empty dependency directory is not installed state.
Failed output validation records the provider, command, install directory, and
exact `missing_outputs` paths in the hydration outcome.

## Related

- [component](component.md)
