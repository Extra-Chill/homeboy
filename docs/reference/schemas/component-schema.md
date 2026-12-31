# Component Schema

Component configuration defines buildable and deployable units stored in `components/<id>.json`.

## Schema

```json
{
  "id": "string",
  "name": "string",
  "local_path": "string",
  "remote_path": "string",
  "default_verify_gates": ["shell command"],
  "default_verify_gates_cover": ["package-id"],
  "agent_task": { "gate_timeout_seconds": 3600 },
  "build_artifact": "string",
  "deploy_strategy": "command",
  "command_deploy": { "apply": "string" },
  "deploy_together": ["component-id"],
  "artifact_inputs": [
    {
      "component": "string",
      "artifact": "string",
      "target": "string",
      "sha256": "string"
    }
  ],
  "extract_command": "string",
  "version_targets": [
    {
      "file": "string",
      "pattern": "string",
      "artifact_path": "string"
    }
  ],
  "changelog_target": "string",
  "hooks": {
    "pre:version:bump": ["shell command"],
    "post:version:bump": ["shell command"],
    "post:release": ["shell command"],
    "post:deploy": ["shell command"]
  },
  "scripts": {
    "lint": ["shell command"],
    "test": ["shell command"],
    "build": ["shell command"],
    "bench": ["shell command"],
    "trace": ["shell command"]
  },
  "env": {
    "KEY": "value"
  },
  "runtimes": { "node": { "version": "24" } },
  "extensions": {},
  "release": {}
}
```

## Fields

### Required Fields

- **`id`** (string): Unique component identifier, derived from `local_path` directory name (lowercased)
- **`local_path`** (string): Absolute path to local **source / git checkout** directory, `~` is expanded
- **`remote_path`** (string): Remote path relative to project `base_path` (the **deploy target**)
- **`build_artifact`** (string, for artifact deploys): Build artifact path relative to `local_path`, must include filename

> **Important:** `local_path` must point to a **git repository / source checkout**, not the production deploy target. The deploy target is derived from `project.base_path + component.remote_path`. If `local_path` points to the deployed directory, builds will run inside production and uncommitted-changes checks will fail (the directory isn't a git repo). This is a common misconfiguration after server migrations.

### Optional Fields

- **`name`** (string): Human-readable component name, defaults to `id`
- **`agent_task.gate_timeout_seconds`** (integer, optional): Default wall-clock budget in seconds for each Cook verification gate. An explicit `--gate-timeout-seconds` takes precedence; if neither is set, Cook uses 1800 seconds.
- **`default_verify_gates_cover`** (optional array of component IDs): Declares which registered components inside this component's directory its `default_verify_gates` test. Cook omits a listed component's inferred test gate only when all of the covering defaults will run: as caller gates, as applied component defaults, or in the changed-component test gate. A change inside a covered component also triggers its covering component's changed-path check. Keep the declaration limited to packages the default commands actually test when they change. IDs absent from the checkout or outside the covering directory are ignored. Cook logs the omissions and `cook --preview` lists them under `resolved.gates.skipped_tests`. Explicit gates and lint gates are unchanged.
- **`default_verify_gates`** (array): Public verification commands used by `agent-task cook` when no `--verify` or private verification gates are supplied. Explicit per-run gates take precedence. Defaults do not satisfy Cook admission: a Cook that commits, pushes, and opens a PR still needs an explicit `--verify`/`--private-verify` gate (or a declared repro), so defaults fill only repro-declared and `--no-finalize` Cooks, and `--preview` refuses exactly when the real run does. Cook starts every gate at the destination repository root. For sub-component defaults, Cook generates an explicit `cd` to the repository-relative component path before running the declared commands. Independently of this field, when the component declares lint support (`scripts.lint` or a linked lint extension), Cook also requires `homeboy review lint <component> --path <repository-relative-component-path>` before promotion unless a gate already runs `review lint` or the operator passes `--no-component-lint-gate`. This lint gate runs first, ahead of the declared gates, and is differential: it sets `HOMEBOY_LINT_BASE` and `--changed-since` to the Cook base, so it fails only on findings the candidate introduces, as CI's lint does. An explicit plain `homeboy review lint <component>` gate (a single Homeboy invocation with no `--changed-since`, `--changed-only`, `--baseline`, `--ignore-baseline`, `--ratchet`, `--file` or `--glob`) is resolved to the same Cook-base form; Cook prints the rewrite and the preview lists the resolved command. `recover --regate` runs that same form. Lint gates that carry an explicit scope or baseline flag, or that are shell programs, run as written. In a checkout with several registered components, Cook also tests each component that declares test support and changed since the Cook base, unless the operator passes `--no-component-test-gate`. A component that declares `default_verify_gates` is tested with those gates (with `__HOMEBOY_COOK_BASE_SHA__` bound to the Cook base); any other component runs `homeboy review test <component> --path <repository-relative-component-path>`. Components whose `review test` or declared defaults are already among the Cook's gates are not tested twice. Declare a scope-proportional default when a component's full suite cannot finish inside one gate budget: Homeboy's own `homeboy.json` runs `scripts/cook-changed-crate-tests.sh __HOMEBOY_COOK_BASE_SHA__`, which tests only the workspace crates the candidate changed and leaves their dependents to pull request CI.
- **`deploy_strategy`** (string): Selects how the component is applied. Set `command` to let a host-owned command apply the release instead of uploading an artifact.
- **`command_deploy`** (object, required for `deploy_strategy: "command"`):
  - **`apply`** (string, required): Command to run over SSH. `{{version}}` is replaced with the selected release version. Configure `version_targets` to read the installed version at `remote_path`. See [Command deploys](../../commands/deploy.md#command-deploys) for exit codes and verification.
- **`extract_command`** (string): Command to execute after artifact upload, runs inside target directory
  - Supports template variables: `{artifact}`, `{targetDir}`
- **`version_targets`** (array): List of version detection patterns
  - **`file`** (string): Path to file containing version (relative to `local_path`). This is the **source** path that the version bump writes to.
  - **`pattern`** (string): Regex pattern to extract version (first capture group)
- **`changelog_target`** (string): Path to changelog file (relative to `local_path`)
- **`runtimes`** (object): Runtime IDs mapped to version requirements, for example `"runtimes": { "node": { "version": "24" } }`. Works without extensions and takes precedence over extension settings and detected or required versions in `homeboy component env`. CI setup installs those runtimes.
- **`extensions`** (object): Extension-specific settings
  - Keys are extension IDs (e.g., `"wordpress"`, `"rust"`)
  - Values are flat extension setting objects; `version` is reserved for extension version constraints
- **`scripts`** (object): Component-owned shell commands for extension-shaped capabilities
  - Supported keys: `lint`, `test`, `build`, `bench`
  - Each value is an array of shell commands run sequentially in `local_path`
  - Resolution order is `scripts.<capability>` first, then linked extension support, then not-applicable
  - Scripts receive the same runner env paths (`HOMEBOY_COMPONENT_ID`, `HOMEBOY_COMPONENT_PATH`, `HOMEBOY_RUN_DIR` and sidecar file vars when relevant) as extension runners, with `HOMEBOY_EXTENSION_ID=component-script`
   - Use `scripts.build`, not `build_command`; `build_command` is still only a diagnostic output field.
- **`managed_execution.shared_cargo_target`** (boolean): Enable managed Cargo targets for component scripts, self-checks, extension-runner test/lint/review, and Cook providers. Managed runs build in private targets seeded from a compatibility-keyed warm cache. Concurrent Cook providers on the same cache contract use separate private targets. Warm-cache seeding and publication can be skipped when the cache is busy. Where supported, an explicit `CARGO_TARGET_DIR` remains caller-owned; relative overrides resolve under the component checkout. Homeboy tracks explicit targets in its own lifecycle registry without removing the caller's target path.
- **`env`** (object): Component-scoped environment variables applied to Homeboy-managed capability runs for the component
  - Applies to component scripts and extension runners for managed build/test/lint/bench/trace/deps-style capability execution.
  - Per-run environment variables supplied by command workflows are applied after component config and win on key conflicts.
  - `homeboy review build` reports configured keys as `active_env_keys` so cache/debug configuration is visible without exposing values.
  - Example: set `"CARGO_TARGET_DIR": "/path/to/shared/rebuildable/cargo-target"` for a Rust component without adding Rust-specific Homeboy behavior.
  - Run validation through a managed component capability to receive this retention evidence. A raw `cargo` command launched outside Homeboy is outside its lifecycle boundary and is not intercepted.
- **`artifact_inputs`** (array): Producer artifacts to resolve and compose into this component's build artifact after this component builds
  - **`component`** (string): Producer component ID to build before composition
  - **`artifact`** (string): Producer artifact path or glob, resolved relative to the producer `local_path`
  - **`target`** (string): Relative path where the producer artifact is placed inside the consumer artifact
  - **`sha256`** (string, optional): Expected producer artifact SHA-256; comparison is case-insensitive
  - The resolved input metadata is generic (`component`, resolved `artifact`, `target`, `sha256`). The current writer implementation supports ZIP consumer artifacts and writes each input at `target` inside the ZIP.
- **`deploy_together`** (array): Component IDs that must be deployed in the same operation as this component
  - Use this when separately tracked components form one runtime contract, such as a WordPress plugin and theme that must stay in sync.
  - Deploy planning fails closed when a selection includes only part of a declared group. Select all coupled components explicitly or use `--all` for the project.
- **`release`** (object): Component-scoped release configuration
  - **`enabled`** (boolean): Whether release pipeline is enabled
  - **`owner`** (`local` or `ci`, default `local`): Who cuts releases. `ci` declares that the component's CI release workflow (homeboy-action) computes and publishes every release. A local `homeboy release` then reports `status: "ci_owned"` and exits `0` without planning, gating, or mutating. The CI caller is recognized by `HOMEBOY_RELEASE_CALLER=ci` or `GITHUB_ACTIONS=true`. See [CI-owned releases](../../commands/release.md#ci-owned-releases).
  - **`publish`** (boolean): Whether extension-provided registry/package publication is permitted; defaults to enabled when absent. Set `false` for components delivered exclusively through GitHub Release assets. GitHub Release creation and asset upload remain enabled independently.
  - **`steps`** (array): Release step definitions
  - **`settings`** (object): Release pipeline settings
  - **`package_coverage`** (array): Optional ZIP completeness mappings for transformed archive layouts
    - **`artifact`** (string): Archive-relative ZIP path or glob pattern, normalized to slash-separated form
    - **`artifact_match`** (`exact` or `glob`, default `exact`): Selects literal path equality or glob matching explicitly; each declaration must match exactly one emitted ZIP
    - **`source_roots`** (array): One or more non-overlapping repository-relative source directories
    - **`archive_root`** (string): Archive-relative directory where each selected source root's contents are packaged
    - Unmapped ZIP artifacts use the identity-layout completeness check. Mapped archive paths are checked exactly.
    - Both checks omit tracked files excluded by the component-root `.buildignore`. For example, `src/` can exclude Vite inputs while tracked compiled CSS under `assets/` still has to ship. A tracked file of any type that a `+ ` rule re-includes ahead of a matching exclusion has to ship too, unless `scopes` leave it out. `.buildignore` does not affect which commits trigger a release.
  - **`gates`** (array): Declared release gates run against the packaged artifact after packaging and before tagging. Gates run in declaration order, fail-fast; a non-zero exit blocks the release before any tag or publication, the way a failing test does. `--dry-run` lists the gates without running them.
    - **`id`** (string, required): Unique gate identifier
    - **`run`** (string, required): Command run from the component root after packaging; `{artifact}` is replaced with the shell-quoted path of the selected built artifact
    - **`artifact`** (object, optional): Selects which built artifact the gate receives; absent selects the release's primary artifact
      - **`profile`** (string): Packaging profile matched against built artifact file names; must select exactly one artifact
      - **`path`** (string): Exact component-relative artifact path
    - **`evidence`** (string, optional): Component-relative directory the gate writes; Homeboy copies it into the release run's durable artifacts (`<artifacts>/release/<component>/<version>/gates/<gate-id>/`) whether the gate passes or fails

    ```json
    "release": {
      "gates": [
        {
          "id": "html-site-import",
          "artifact": { "profile": "html-site-import" },
          "run": "node tools/run-release-import-gate.mjs --zip {artifact}",
          "evidence": "release-import-gate-evidence"
        }
      ]
    }
    ```

### Runtime Requirements

`homeboy component env` reports runtime requirements in a generic `runtimes` map:

```json
{
  "command": "component.env",
  "id": "example",
  "extension": "example-extension",
  "runtimes": {
    "php": { "version": "8.2", "source": "component" },
    "node": { "version": "22", "source": "extension:example-extension" }
  }
}
```

Runtime IDs are extension-owned strings. `source` is `component` for component config or detector output and `extension:<id>` for extension-provided defaults. Component extension settings and detector output must use the canonical `runtimes` map with object values containing `version`.

### Hook Fields

- **`hooks`** (object): Lifecycle hook commands keyed by event name
  - `pre:version:bump`: Commands to run before version targets are updated
  - `post:version:bump`: Commands to run after version files are updated
  - `post:release`: Commands to run after the release pipeline completes
  - `post:deploy`: Commands to run on the deployment target after deploy
  - Each value is an array of shell commands run sequentially

## local_path vs remote_path

```
local_path (source)                          remote_path (deploy target)
┌──────────────────────────┐                ┌──────────────────────────────────────────┐
│ ~/repos/extrachill-api/  │  ── build ──▶  │ /var/www/site/wp-content/plugins/        │
│ (git checkout, builds    │    deploy      │ extrachill-api/                          │
│  run here)               │                │ (project.base_path + remote_path)        │
└──────────────────────────┘                └──────────────────────────────────────────┘
```

- **`local_path`** — where the code lives on your dev machine (a git repo)
- **`remote_path`** — where it gets deployed on the server (relative to the project's `base_path`)

Setting `local_path` to the same directory as the deploy target is a misconfiguration — builds would run in production and `homeboy deploy` would fail uncommitted-changes checks.

## Example

```json
{
  "id": "extrachill-api",
  "name": "Extra Chill API",
  "local_path": "/Users/dev/extrachill-api",
  "remote_path": "wp-content/plugins/extrachill-api",
  "build_artifact": "build/extrachill-api.zip",
  "extract_command": "unzip -o {{artifact}} && rm {{artifact}}",
  "version_targets": [
    {
      "file": "composer.json",
      "pattern": "\"version\":\\s*\"([^\"]+)\""
    }
  ],
  "changelog_target": "CHANGELOG.md",
  "hooks": {
    "pre:version:bump": [
      "./scripts/verify-generated-sources"
    ],
    "post:version:bump": [
      "./scripts/refresh-versioned-artifacts"
    ],
    "post:release": [
      "echo 'Release complete!'"
    ]
  },
  "env": {
    "SHARED_BUILD_CACHE": "/path/to/shared/rebuildable-cache"
  },
  "extensions": {
    "wordpress": {
      "php_version": "8.1"
    }
  },
  "release": {
    "enabled": true,
    "package_coverage": [
      {
        "artifact": "dist/runtime-bundle.zip",
        "artifact_match": "exact",
        "source_roots": ["packages/runtime"],
        "archive_root": "runtime-bundle"
      }
    ],
    "steps": [
      {
        "id": "preflight.test",
        "type": "preflight.test",
        "label": "Run Tests"
      }
    ]
  }
}
```

## Version Target Format

Version targets use regex to extract semantic versions from files. The pattern must include a capture group for the version string.

Common patterns:
- Composer: `\"version\":\\s*\"([^\"]+)\"`
- Cargo: `^version\\s*=\\s*\"([^\"]+)\"`
- Package.json: `\"version\":\\s*\"([^\"]+)\"`
- WordPress plugin header: `Version:\\s*([\\d.]+)`

## Extract Command Context

The `extract_command` runs inside the target directory after artifact upload. The working directory is:
- `project.base_path + component.remote_path`

Available template variables:
- **`{artifact}`** - The uploaded artifact filename only
- **`{targetDir}`** - Full target directory path

## Storage Location

Components are stored as individual JSON files under the OS config directory:
- **macOS/Linux**: `~/.config/homeboy/components/<id>.json`
- **Windows**: `%APPDATA%\homeboy\components\<id>.json`

## Related

- [Component command](../../commands/component.md) - Manage component configuration
- [Hooks system](../../architecture/hooks.md) - Lifecycle hooks for version and release operations
- [Project schema](project-schema.md) - How components link to projects
- [Extension manifest schema](extension-manifest-schema.md) - Extension configuration structure
