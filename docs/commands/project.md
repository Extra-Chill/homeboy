# `homeboy project`

## Synopsis

```sh
homeboy project [OPTIONS] <COMMAND>
```

## Common Workflows

### Linking Components to a Project

After creating a repo-owned component config, attach that checkout to a project:

```sh
homeboy project components attach-path my-project /path/to/component-repo

# Or replace all component attachments at once
homeboy project components set my-project --json '[{"id":"component-1","local_path":"/repo/component-1","remote_path":"wp-content/plugins/component-1"}]'
```

`attach-path` discovers the component from the checkout's `homeboy.json` and
adds a project attachment for that repo path.

## Subcommands

### `list`

```sh
homeboy project list
```

### `show`

```sh
homeboy project show <project_id>
```

The `component_readiness` object is keyed by component ID. Each entry reports `deploy_ready` and, when blocked, `deploy_blockers`. Readiness here describes configuration; `deploy --dry-run` also probes the selected target's runtime.

Arguments:

- `<project_id>`: project ID

### `resolve-path`

```sh
homeboy project resolve-path <path>
```

Resolves a filesystem path inside a configured project `base_path` to its Homeboy project.

### `create`

```sh
homeboy project create [OPTIONS] [<id>] [<domain>]
```

`create` supports two modes:

- **CLI mode**: pass `[<id>] [<domain>]` as positional arguments.
- **JSON mode**: pass `--json <spec>` (CLI mode arguments are not required).

Options:

- `--json <spec>`: JSON input spec for create/update (single object or bulk; see below)
- `--skip-existing`: skip items that already exist (JSON mode only)
- `--server-id <server_id>`: optional server ID
- `--base-path <path>`: optional base path (local or remote depending on server configuration)
- `--table-prefix <prefix>`: optional table prefix (only used by extensions that care about table naming)

Arguments (CLI mode):

- `[<id>]`: project ID
- `[<domain>]`: public site domain

JSON mode:

- `<spec>` accepts `-` (stdin), `@file.json`, or an inline JSON string.
- The payload is the project object (single or array for bulk).

Single:

```json
{ "id": "my-project", "domain": "example.com" }
```

Bulk:

```json
[
  { "id": "my-project", "domain": "example.com" },
  { "id": "my-project-2", "domain": "example.com" }
]
```

JSON output:

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

CLI mode:

```json
{
  "command": "project.create",
  "project_id": "<project_id>",
  "project": { }
}
```

JSON mode:

```json
{
  "command": "project.create",
  "import": {
    "results": [{ "id": "<project_id>", "action": "created|updated|skipped|error" }],
    "created": 1,
    "updated": 0,
    "skipped": 0,
    "errors": 0
  }
}
```

## Local Projects

Projects without a `--server-id` execute commands locally instead of via SSH. Homeboy is environment-agnostic - it works the same way regardless of whether your local environment uses Docker, native installs, or any other setup.


### Creating a Local Project

```sh
homeboy project create <id> <domain> --base-path <local-path>
```

Example:

```sh
homeboy project create my-site my-site.local \
    --base-path "/path/to/site/public"
```

### What Works Locally

All commands execute locally when no `server_id` is configured:

- **Extension CLI tools** (`homeboy wp`, `homeboy cargo`, or extension-provided verbs) - execute in local shell
- **Extension platform behaviors** - project discovery, version patterns, etc.

### What Requires a Server

Only these commands require `server_id`:
- `homeboy deploy` - uploads artifacts to remote server

## Subcommands (continued)

### `set`

```sh
homeboy project set <project_id> --json <JSON>
homeboy project set <project_id> --base64 <BASE64_JSON>
homeboy project set --json <JSON>   # project_id may be provided in JSON body
```

Updates a project by merging a JSON object into `projects/<id>.json`.
Arbitrary project updates must use `--json` or `--base64`; positional JSON and positional `key=value` updates are not accepted.

Options:

- `--json <JSON>`: JSON object to merge into config (supports `@file` and `-` for stdin)
- `--base64 <BASE64_JSON>`: Base64-encoded JSON object for shell-sensitive payloads
- `--replace <field>`: replace the supplied field instead of merging it (repeatable)

Notes:

- `set` takes no individual field flags; use `--json` and provide the fields you want to update.
- Use `null` in JSON to clear a field (for example, `{"server_id": null}`).

JSON output:

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

```json
{
  "command": "project.set",
  "project_id": "<project_id>",
  "project": { },
  "updated": ["domain", "server_id"],
  "import": null
}
```

JSON output (`list`):

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

```json
{
  "command": "project.list",
  "entities": [
    {
      "id": "<project_id>",
      "domain": "<domain>"
    }
  ],
  "projects": [
    {
      "id": "<project_id>",
      "domain": "<domain>"
    }
  ]
}
```

`entities` is the canonical key for the rows of every row-shaped `list` command, and is always present (`[]` when no projects are configured). `projects` carries the same rows and is **deprecated**: it is kept only for a deprecation window and will be removed. Read `data.entities`.

JSON output (`show`):

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

```json
{
  "command": "project.show",
  "project_id": "<project_id>",
  "project": { },
  "import": null
}
```

`project` is the serialized `ProjectRecord` (`{ id, config }`).

### `components`

```sh
homeboy project components <COMMAND>
```

Manage the list of components associated with a project.

#### `components list`

```sh
homeboy project components list <project_id>
```

Lists component IDs and the resolved component configs.

JSON output:

```json
{
  "command": "project.components.list",
  "project_id": "<project_id>",
  "components": {
    "action": "list",
    "project_id": "<project_id>",
    "component_ids": ["<component_id>", "<component_id>"],
    "components": [ { } ]
  }
}
```

#### `components attach-path`

```sh
homeboy project components attach-path <project_id> <local_path>
```

Attaches a repo path for a project component discovered via that repo's
`homeboy.json`. In a monorepo, every nested component already in the project
(plus the root component) is rebound to the checkout. `--dry-run` and apply
report the same selection:

- `attached_component_ids`: every component bound to the checkout, sorted.
- `attached_component_id`: present only when exactly one component attached.
- `monorepo.components[].deployable`: `true` when the component declares a
  deploy artifact (`build_artifact`) or package contract (`package_artifacts`).
  Aggregate/repository components are `false` and are never suggested as deploy
  targets; `monorepo.summary` lists both groups for humans.
- `next_actions`: the deploy command when one component is deployable, or a
  single entry asking you to choose among the deployable IDs when several are.

#### `components remove`

```sh
homeboy project components remove <project_id> <component_id> [<component_id>...]
```

Removes components from the project. Errors if any provided component ID is not currently attached.

#### `components clear`

```sh
homeboy project components clear <project_id>
```

Removes all components from the project.

#### `components set`

```sh
homeboy project components set <project_id> --json '<attachments-json>'
```

Replaces the full component attachment list on the project. The JSON payload is
an array of attachments with fields such as `id`, `local_path`, and
`remote_path`.

You can also do this via `project set` by merging `components`:

```sh
homeboy project set <project_id> --json '{"components":[{"id":"example-theme","local_path":"/repo/example-theme","remote_path":"wp-content/themes/example-theme"}]}'
```

Example:

```sh
homeboy project components set example-project --json '[{"id":"example-theme","local_path":"/repo/example-theme","remote_path":"wp-content/themes/example-theme"}]'
```

JSON output:

```json
{
  "command": "project.components.set",
  "project_id": "<project_id>",
  "components": {
    "action": "set",
    "project_id": "<project_id>",
    "component_ids": ["<component_id>", "<component_id>"],
    "components": [ { } ]
  },
  "updated": ["components"]
}
```

### `delete`

```sh
homeboy project delete <project_id>
```

Deletes a project configuration.

### `init`

```sh
homeboy project init <project_id>
```

Initializes the configured project directory.

### Status dashboard

```sh
homeboy project status [PROJECT]
homeboy project status --global
```

#### Three modes

`homeboy project status` behaves differently depending on whether you pass a project:

- **`homeboy project status`** (no project) — an inventory-free local snapshot. It
  reports controller freshness and live dispatch readiness. It explicitly
  marks CWD/context, Git, runner, and control-plane inventory as `not_checked`;
  it makes no claim that the CWD is registered or unregistered. Use
  `homeboy project status --full` for the complete workspace/context report, or
  `homeboy project status --all` for component inspection.
- **`homeboy project status <project>`** — a **target-accurate** dashboard that
  compares each component's installed-on-target version against its latest
  release tag and reports `current` / `outdated` / `pinned_current`.
- **`homeboy project status --global`** — a bounded, local control-plane snapshot from
  any CWD. It reads the controller update cache, local daemon state, persisted
  runner sessions, bounded observation pages, and registered inventory counts.
  It does not fetch component remotes, inspect releases, or contact runners.
  Its filesystem-backed snapshot runs in a supervised child with a 25-second
  budget inside the shared 30-second deadline; if it stalls, the parent returns
  `partial` controller freshness and per-subsystem follow-up commands instead of
  waiting indefinitely.

`--global` is the fast answer to "is this controller able to operate?" Its
payload is count-only for runners, activities, projects, and components, with
explicit drill-down commands. Runner freshness is intentionally reported as
unverified in this snapshot because proving it requires a runner-specific
inspection; use `homeboy runner status --full` for that bounded remote work.
When the local daemon is not admitting work, the snapshot returns
`homeboy daemon recover` as the repair command (dry-run by default).

The default snapshot emits named stderr progress for its controller-cache and
compact-snapshot phases. It does not perform context, inventory, Git, or runner
enrichment, so mounted or unavailable inventory storage cannot delay it. Use
`--full`, `--all`, a registry scope, project status, or `--global` to opt into
the corresponding detailed inspection. Component filters and `--refresh` need
an explicit component scope or `--all`; unscoped use returns an actionable
validation error rather than an empty snapshot. `--full`, `--all`, and registry
scopes run context/inventory resolution in an isolated same-binary child. The
parent reports named progress, caps both child output streams, and terminates
the child process group at the shared 30-second deadline. A timed-out or failed
probe returns a typed `partial` result that retains the parent controller facts,
names the stopping phase, and includes a deterministic `replay_commands` entry.
Once component inspection starts, Git and remote probes share that budget, with
independent local-Git and fetch deadlines.

`--full` is exclusively the context report. It rejects component filters and
`--refresh` rather than silently ignoring them. Use `--all` or an explicit
component scope for filtered or refreshed component inspection.

#### `ready_to_deploy` is git-state only (read this)

In the plain `homeboy project status` summary, `ready_to_deploy` lists components that
are in a **clean release state**: no uncommitted changes and no commits since
the last version tag — i.e. they *have a release tag that could be deployed*.

It does **not** mean the deploy target is behind. A component can be
`ready_to_deploy` while the target already runs that exact version, so acting on
the list blindly re-deploys components that are already live (a phantom
backlog). When `ready_to_deploy` is non-empty, the JSON output includes a
`ready_to_deploy_note` field repeating this caveat.

For the question *"what actually needs deploying right now?"*, run
`homeboy project status <project>` and look at the components reported as `outdated`
(installed version != latest release tag).

#### `unreleased_merges` — merged-but-not-live detection (read this)

`ready_to_deploy` (and `--ready`) compare the **local checkout** against the
latest tag, so they answer *"is my local git state ahead of the latest tag"*.
There is a higher-stakes inverse question they cannot answer:

> **"This PR is merged to `main` — is its code actually running on prod yet?"**

A merged PR has three states and only the last is live:

1. **merged-not-released** — merged on `origin/<default-branch>`, but no release
   tag covers it → the new ability/CLI/code **does not exist on prod**.
2. **released-not-deployed** — tagged, but the prod install runs an older
   version.
3. **live**.

Reading a merged-PR list alone produces a false "✅ shipped" for
merged-not-released code. The plain `homeboy project status` summary surfaces this as
`unreleased_merges`: per component, the count of commits on
`origin/<default-branch>` that are **past the latest release tag** (merge commits
excluded). Because it measures `origin/<default-branch>` (refreshed by the same
tag/branch fetch used for upstream drift), it is robust to a stale local checkout
— unlike `ready_to_deploy`, which depends on a fresh local HEAD.

When `unreleased_merges` is non-empty the JSON output includes an
`unreleased_merges_note` repeating the caveat. To check the **released →
deployed** axis (installed version vs latest tag), run `homeboy project status <project>`
and look at `outdated`. Together, `unreleased_merges` (tag-vs-merged),
`ready_to_deploy` (local-vs-tag), and the project dashboard's `outdated`
(installed-vs-tag) close the merged → released → deployed chain.

#### `controller` — is the binary reporting this actually current?

Every freshness signal above is measured *against the `homeboy` binary running
the command*. A controller can sit two minor releases behind while it reports
on everything else, so the binary itself is measured too.

Both the summary and the project dashboard carry a `controller` object:

```json
{
  "controller": {
    "status": "behind_minor",
    "stale": true,
    "escalated": true,
    "running_version": "0.327.0",
    "build_identity": "homeboy 0.327.0+ed33954781a9",
    "git_commit": "ed33954781a9",
    "latest_version": "0.329.1",
    "minor_releases_behind": 2,
    "checked_at": 1754320550,
    "cache_age_secs": 900,
    "detail": "STALE: homeboy 0.327.0+ed33954781a9 is 2 minor release(s) behind v0.329.1 — run `homeboy upgrade`",
    "remediation": "homeboy upgrade"
  }
}
```

- `status` is one of `current`, `ahead`, `behind_patch`, `behind_minor`,
  `behind_major`, `unknown`. It is emitted whether or not the controller is
  stale, so a reader can tell *"checked, current"* from *"never checked"*
  instead of reading silence as health.
- `escalated` is `true` past **more than one minor release behind** (or any
  major). At that distance the controller is dispatching work whose behavior it
  may not model correctly — the controller-side analogue of the runner version
  checks. When it is set, the `detail` line is prefixed `STALE:` and is also
  written to stderr.
- `unknown` covers an offline host, a first run, and an update check disabled
  via `HOMEBOY_NO_UPDATE_CHECK` or `homeboy config set /update_check false`. An
  unestablished verdict is never reported as `current` and never warns.

**Cost.** No network call is made by `status`. The latest published release is
read from the same daily cache the startup update check already maintains, so
the whole surface is one small file read per command and at most one network
call per day. A cache older than one day is reported as an aged cached
observation, not a current-version verdict; it includes its age and directs you
to `homeboy upgrade --check` for a live answer. A failure to check degrades to
`unknown`; it never fails a command.

**What is not reported.** The commit delta (`215 commits behind`) needs a source
checkout with a fresh `origin/main`, which a packaged install does not have. The
release delta is reported instead, with the running build's embedded git commit
alongside it so anyone holding a checkout can compute the commit delta
themselves.

#### Common filters

- `--full` — show the full workspace/context report
- `--uncommitted` — show only components with uncommitted changes
- `--needs-release` — show only components that need a release
- `--ready` — show only components in a clean release state (git state only — not a target diff)
- `--docs-only` — show only components with docs-only changes
- `--unreleased` — show only components carrying merged-but-unreleased work (commits on `origin/<default-branch>` past the latest release tag)
- `--all` — show all components regardless of current directory context
- `--global` — show the local, count-only control-plane snapshot from any CWD; no component remote fetches or runner probes
- `--outdated` — (project mode) show only components whose installed-on-target version is behind the latest release

#### Scope selectors

Use a project ID (positional or `--project`), `--rig`, or `--workspace` to scope the report. For a single component or checkout, use `homeboy component show <id>` or `homeboy component show --path <path>`.

For live server health without the version dashboard, run `homeboy project status <project-id> --health-only`.

### `pin`

```sh
homeboy project pin <COMMAND>
```

Pins are frequently accessed remote files. Each subcommand returns a
`project.pin.<action>` envelope with the project ID and a `pin` object.

#### `pin list`

```sh
homeboy project pin list <project_id>
```

JSON output:

```json
{
  "command": "project.pin.list",
  "project_id": "<project_id>",
  "pin": {
    "action": "list",
    "project_id": "<project_id>",
    "items": [
      {
        "path": "<path>",
        "label": "<label>|null",
        "display_name": "<display-name>"
      }
    ]
  }
}
```

#### `pin add`

```sh
homeboy project pin add <project_id> <path> [--label <label>]
```

Returns `pin.added: { "path": "<path>" }`.

#### `pin remove`

```sh
homeboy project pin remove <project_id> <path>
```

Returns `pin.removed: { "path": "<path>" }`.

#### `pin update`

```sh
homeboy project pin update <project_id> <path> --label <label>
```

Returns the updated item as `pin.updated`.

#### `pin rename`

```sh
homeboy project pin rename <project_id> <old_path> <new_path>
```

Returns `pin.removed`, `pin.added`, and the renamed item as `pin.updated`.

### `rename`

```sh
homeboy project rename <project_id> <new_id>
```

Renames a project by changing its ID.

Notes:

- `new_id` is lowercased before writing.
- The project is moved from `projects/<old-id>.json` to `projects/<new-id>.json`.
- Component references are updated automatically.

Example:

```sh
homeboy project rename my-project my-new-project
```

JSON output:

```json
{
  "command": "project.rename",
  "project_id": "<project_id>",
  "new_id": "<new_id>",
  "renamed": true
}
```

### `remove`

```sh
homeboy project remove <project_id> --json '<JSON>'
homeboy project remove <project_id> '<JSON>'
```

Removes items from project configuration arrays.

Options:

- `--json <JSON>`: JSON object to remove from config (supports `@file` and `-` for stdin)

Note: Use this to remove specific fields or array items from project configuration.
Use `project components remove` for component attachments.

Example:

```sh
# Remove a shared table entry
homeboy project remove my-project --json '{"shared_tables": ["wp_users"]}'
```

JSON output:

```json
{
  "command": "project.remove",
  "project_id": "<project_id>",
  "removed": ["shared_tables"],
  "project": {}
}
```

## Related

- [JSON output contract](../architecture/output-system.md)
