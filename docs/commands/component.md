# `homeboy component`

Manage standalone component configurations stored under `components/<id>.json`.

## Synopsis

```sh
homeboy component [OPTIONS] <COMMAND>
```


## Subcommands

### `deps`

Inspect and manage provider-backed dependencies. See [component deps](component-deps.md).

### `changed`

```sh
homeboy component changed --base <ref> --head <ref> [--path <repo>] \
  [--format json|matrix|ids] [--shared-path <glob> ...]
```

Discover components from checkout manifests, map changed files to their deepest
owner, and expand to same-repo `validation_dependencies` dependents. Release and
deploy scope excludes are respected. Shared paths select all components. Matrix
output is raw `{"include":[{"component":"id","path":"dir"}]}` (root path `.`).

See [monorepo deploys](../guides/monorepo-deploys.md) for detailed semantics and a
deploy-on-merge GitHub Actions workflow using `homeboy deploy <id> --ref <sha>`.

### `create`

```sh
homeboy component create [OPTIONS]
```

The component ID comes from an existing `homeboy.json` `id` when present; otherwise it is derived from the `--local-path` directory name (lowercased). For example, `--local-path /path/to/extrachill-api` creates a component with ID `extrachill-api`.

Options:

- `--local-path <path>`: absolute path to local **source / git checkout** directory (required; ID derived from directory name; `~` is expanded). Must be a git repo — not the production deploy target (see [component schema](../reference/schemas/component-schema.md#local_path-vs-remote_path))
- `--remote-path <path>`: remote path relative to project `base_path` (required for deployable components unless already present in `homeboy.json`)
- `--build-artifact <path>`: build artifact path relative to `local_path` (required for artifact deploys; must include a filename)
- `--version-target <TARGET>`: version target in format `file` or `file::pattern` (repeatable)
- `--version-targets <JSON>`: version targets as a JSON array (supports `@file.json` and `-` for stdin)
- `--extract-command <command>`: command to run after upload (optional; supports `{artifact}` and `{targetDir}`)
- `--changelog-target <path>`: changelog path relative to `local_path`
- `--extension <extension>`: extension this component uses (repeatable)
- `--project <project>`: attach the component to a project after creation

`component create` initializes repo-owned `homeboy.json` from explicit flags,
then registers the component for ID-based discovery.

When `<local_path>/homeboy.json` already exists, it is the source of truth:
`create` loads it and overlays only the flags passed explicitly
(`--remote-path`, `--build-artifact`, `--version-target(s)`,
`--extract-command`, `--changelog-target`, `--extension`). Fields not named on
the command line (for example existing `extensions`, `version_targets`, or
`remote_path`) are kept, `--extension` adds to the existing extension map, and
the file is rewritten only when the overlay changes something. A plain
`homeboy component create --local-path <repo>` leaves an existing valid
`homeboy.json` byte-for-byte unchanged and only writes the standalone
registration. An invalid existing `homeboy.json` fails with a validation error
and is not overwritten. Changelog auto-detection only applies when no
`homeboy.json` exists yet.

#### Extract Command Execution Context

The `extract_command` runs **inside the target directory**. During deploy, Homeboy:
1. Creates the target directory (`remote_path` joined to project `base_path`)
2. Uploads the artifact into that directory
3. cd's into the target directory
4. Executes your `extract_command`

**Template variables:**
- `{artifact}` - The uploaded artifact filename (not a path, just the filename)
- `{targetDir}` - The full target directory path

**Important:** Since the command runs inside the target directory, your extract logic must account for where files end up relative to the current directory. The agent configuring the component must understand the build output structure to write a correct extract_command.

### `show`

```sh
homeboy component show <id>
```

### `set`

```sh
homeboy component set <id> --json <JSON>
homeboy component set <id> --base64 <BASE64_JSON>
homeboy component set --json <JSON>   # id may be provided in JSON body
homeboy component set <id> --changelog-target "CHANGELOG.md"   # dedicated flag
```

Updates a component by merging a JSON object into `components/<id>.json`.

Options:

- `--json <JSON>`: JSON object to merge into config (supports `@file` and `-` for stdin)
- `--base64 <BASE64_JSON>`: Base64-encoded JSON object for shell-sensitive payloads
- `--replace <field>`: replace the supplied field instead of merging it (repeatable)
- Dedicated flags for common fields: `--local-path`, `--remote-path`, `--build-artifact`, `--extract-command`, `--changelog-target`, `--version-target`, and `--extension`

Arbitrary field updates must use `--json` or `--base64`. Positional JSON, positional `key=value`, and trailing arbitrary `--key value` updates are not accepted.

```sh
homeboy component set my-plugin --json '{"type":"plugin","docs_dir":"docs"}'
```

Notes:

- If the JSON contains an `id` field that differs from `<id>`, the component is automatically renamed first (equivalent to calling `rename`), then the remaining fields are merged. Project references are updated automatically.
- `remote_url` must be a GitHub remote (`https://github.com/<owner>/<repo>.git` or `git@github.com:<owner>/<repo>.git`). Local filesystem paths and unsupported providers are rejected when writing component config.
- Use `null` in JSON to clear a field (for example, `{"changelog_target": null}`).

#### Release configuration

Components may define a `release` block for component-scoped release planning. You can set it with:

```sh
homeboy component set <id> --json '{"release": {"enabled": true, "steps": []}}'
```

Components also define extension usage via `extensions`:

```sh
homeboy component set <id> --json '{"extensions": {"github": {}, "rust": {}}}'
```

`homeboy review build`, `homeboy review lint`, `homeboy review test`, `homeboy bench`, and `homeboy trace` check component-owned `scripts.<capability>` first, then linked extensions. Components do not support a standalone `build_command` field; use `scripts.build` for component-owned shell builds.

```json
{
  "release": {
    "enabled": true,
    "steps": [
      { "id": "build", "type": "build", "label": "Build", "needs": [], "config": {} }
    ],
    "settings": { "distTarget": "homeboy" }
  }
}
```

#### Setting changelog_target

To configure changelog tracking for a component:

```sh
# Using dedicated flag (recommended)
homeboy component set <id> --changelog-target "CHANGELOG.md"
homeboy component set <id> --changelog-target "docs/CHANGELOG.md"

# Using JSON format
homeboy component set <id> --json '{"changelog_target": "docs/CHANGELOG.md"}'
```

Note: `changelog_target` is a string path relative to `local_path`, not an object.

### `delete`

```sh
homeboy component delete <id>
```

Deletion is safety-checked:

- If the component is referenced by one or more projects, the command errors and asks you to remove it from those projects first.

### `rename`

```sh
homeboy component rename <id> <new-id>
```

Renames a component by changing its ID and rewriting any project files that reference the old ID.

Notes:

- `new-id` is lowercased before writing.
- The component is moved from `components/<old-id>.json` to `components/<new-id>.json`.
- Project references are updated by rewriting each project config that uses the component.

Example:

```sh
homeboy component rename extra-chill-api extrachill-api
```

### `list`

```sh
homeboy component list
```

### `projects`

```sh
homeboy component projects <id>
```

Lists all projects that reference the given component. Returns both project IDs and full project objects.

### `shared`

```sh
homeboy component shared [id]
```

Shows which components are shared across projects.

Without an ID, returns a map of all components and the projects using them:

```sh
homeboy component shared
# → my-plugin: [site-a, site-b, site-c]
# → homeboy: [project-1, project-2]
```

With an ID, shows only projects using that specific component:

```sh
homeboy component shared my-plugin
# → [site-a, site-b, site-c]
```

This is useful for:
- Understanding component distribution across your projects
- Planning coordinated deployments

## JSON output

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md). The object below is the `data` payload.

`homeboy component` returns a `ComponentOutput` object.

```json
{
  "command": "component.create|component.show|component.set|component.delete|component.rename|component.list|component.projects|component.shared|component.env|component.reconcile|component.artifacts",
  "component_id": "<id>|null",
  "success": true,
  "updated_fields": ["local_path", "remote_path"],
  "component": {},
  "components": [],
  "project_ids": ["project-1", "project-2"],
  "projects": [],
  "shared": {}
}
```

Notes:

- `updated_fields` is populated for mutations such as `set`, `rename`, `reconcile --apply`, and `artifacts --apply`.
- `rename` does not include the old ID; capture it from your input if needed.
- `project_ids` and `projects` are only populated for `component.projects`.
- `shared` is only populated for `component.shared`.


## Related

- [build](build.md)
- [deploy](deploy.md)
- [project](project.md)
- [JSON output contract](../architecture/output-system.md)


## Shared build package cache

`homeboy review build <project> --all` (or selected project components) uses the
same package artifact cache as deploy and release builds. Evidence includes
`status` (`built` or `cached`), `key` (null for uncacheable inputs), and
`duration_ms`. Workspace inputs build before their consumers. A free lane
starts the next ready build without waiting for other lanes. There are three
lanes by default (`HOMEBOY_BUILD_CONCURRENCY`, 1–32).

Extensions opt in through `build.cache`:

```json
{
  "recipe": "package-v1",
  "toolchains": ["node -p 'process.versions.node.split(\".\")[0]'"],
  "dependencies_setting": "local_workspace_dependencies"
}
```

Toolchain commands print the extension's relevant version identity (for example
Node major or PHP major/minor). The dependency setting holds entries with `path`
and optional `package_dir`, relative to the component. Each dependency must have
a portable `homeboy.json`; cycles are rejected. Core does not interpret language
or package-manager-specific settings.

Keys cover clean git index blobs under the component path, transitive dependency
keys, component configuration, extension id/version, recipe declarations, bundled
build/pre-build script bytes, and declared toolchain output. Dirty or untracked
inputs under any keyed path disable reuse. Builds with changed-scope requests,
undeclared recipes, explicit component environment, or artifact inputs also bypass
the cache conservatively.

`HOMEBOY_BUILD_CACHE_DIR` overrides the default `build-cache` directory beneath
Homeboy's configured artifact root. CI can persist this directory with
`actions/cache`, using Homeboy version as its outer cache namespace. Entries are
published atomically and per-key OS locks serialize builders. Only the exact
package artifact is restored, not dependency install directories. Deploy checks
before detached-source dependency hydration and reports `build.cache` when it
reuses an entry. Keep extension recipe versions current when changing build
helpers or other undeclared inputs; toolchain probes must be deterministic.
