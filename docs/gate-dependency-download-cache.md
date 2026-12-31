# Gate dependency download caches and credentials

## npm and Composer in isolated gates

On Unix runners, executing gates with an isolated HOME get shared download
stores for npm and Composer, even without a dependency adapter. Both tools
expand the literal `~/` in their cache setting against the gate's own HOME, so
the setting does not include a runner or attempt path.

- npm gets `npm_config_cache=~/.npm`. Only `.npm/_cacache` points to the shared
  store; `_npx` installs, logs, and `.npmrc` stay private by default.
- Composer gets `COMPOSER_CACHE_DIR=~/.composer-cache`, which overrides a
  project's `config.cache-dir`. This links only Composer's download cache;
  Composer's home, `auth.json`, and the project's `vendor/` are not shared by
  this mapping.

An explicit gate cache mapping overrides either default. The two stores live
under the runner's runtime-temp root. The existing `runtime-tmp` cleanup
category reclaims idle stores according to its retention policy and does not
remove them while a gate or its dependency setup holds a lease.

## Adapter-declared download caches

Dependency-adapter manifests (`homeboy-extension/dependency-adapter-manifest/v1`)
may opt a package manager into a shared download cache:

```json
{
  "package_managers": [
    {
      "id": "example",
      "download_cache": {
        "env": "EXAMPLE_DOWNLOAD_CACHE",
        "additional_env": ["EXAMPLE_STORE_DIR"],
        "fixed_env": { "EXAMPLE_IMPORT_METHOD": "copy" }
      }
    }
  ]
}
```

The snippet shows only the new fields; existing selection and command declarations
are still required. `env` names the directory variable. The optional
`additional_env` lists other names for the same directory, and `fixed_env` maps
names to literal settings. All names must be valid environment-variable names.
The manager ID must be a single directory name containing ASCII letters, digits,
dots, hyphens, or underscores, and cannot be `.` or `..`.

On Unix, during dependency hydration with gate HOME or XDG isolation enabled,
Homeboy sets the directory variables to the provider's shared runtime cache and
applies the fixed settings. Each provider gets one private, runner-owned store
under the runner's runtime-temp root. Homeboy rejects symlink cache roots and
stores. Hydration holds a lease while the provider uses the store, and a Lab gate
that receives the mapping keeps the lease until its command finishes. Package
managers remain responsible for concurrent cache access. HOME remains isolated;
this mapping does not expose credentials or the operator's home cache.

The `runtime-tmp` cleanup category expires idle stores and evicts the least
recently used stores first when shared runtime caches exceed
`retention.shared_store_max_bytes`. It skips stores with active leases. The old
`controller-state/dependency-download-cache` tree is no longer used or migrated;
cleanup can reclaim it after its newest modification passes the same idle limit.

An explicit `--gate-env` or `--gate-env-from` value wins for each declared variable.
Gate-setup outcomes record the effective mapping in `download_cache`, including
on install failure. Without isolation or without a declaration, behavior is
unchanged. Lab gates also receive the setup's cache mappings unless the gate
already declares one. The automatic npm and Composer mappings above are
recreated for the gate's own HOME rather than carried over from setup. Neither
mapping modifies the controller's process environment.

Extension dependency scripts can return `download_cache` in their
`install-command` response using the same declaration. With `use_adapter_layout`,
a plan that does not declare its own `download_cache` inherits it from the
matching adapter. An isolated gate passes the runner's shared cache root as
`HOMEBOY_DEPENDENCY_DOWNLOAD_CACHE_ROOT`, separately from its isolated Homeboy
data root. Nested hydration, including changed-since lint baseline hydration,
uses the same provider stores. WordPress maps its
declared directory to separate Composer and npm stores and respects explicit
tool cache settings.

An extension can also declare `cache_key_files` (paths relative to the install
root) and `outputs` in that response. For example, WordPress declares
`composer.json`, `composer.lock`, and `vendor/` for standalone locked Composer
installs it can safely reuse. When the baseline and candidate plans match and
the candidate has the declared outputs, hydration copies them before attempting
an install.

## Installed dependency outputs

Lab workspaces can restore declared dependency outputs on the same runner instead
of reinstalling. The cache matches the provider and install command, the contents
of its lockfiles and manifests, the runner's toolchain, and its OS and architecture.
Restores materialize private outputs; the job does not run against a shared
install tree. On Linux, publication first tries to reflink directory outputs.
When reflinks are unavailable (for example on ext4), it stores compressed
archives rather than writing a second expanded tree. If archiving is unavailable,
publication falls back to a private copy. Restoring an archive still writes the
expanded dependency tree to the workspace. Installs without a complete cache key
or output layout run normally.
`agent-task status` and `diagnose` report recorded Lab setup steps with `cache`
set to `hit`, `miss`, or `bypassed` where available. On Linux, the receipt's
`gate.lab.materialize.dependency_hydration` span carries `proc_write_bytes`
when measured. This is a `/proc/self/io` delta including reaped descendants,
separate from the gate command's write count. It does not cover the earlier
workspace transfer or separate dependency clones or runtime setup performed
inside the command. The receipt's `materialization.phase_spans` also records
cache wait, restore, publication, and the provider's `after_restore` command
when they run. Each install attempt has its own span, including failed attempts
that are retried. If setup fails, the receipt retains the spans recorded so far.

The Node.js adapter uses `yarn install --immutable` for Yarn Berry (a `.yarnrc.yml`
or a `packageManager` version of Yarn 2 or later), and `--frozen-lockfile` for
Classic. With the `node-modules` linker, Berry restores its install state and
any unhoisted member `node_modules` trees alongside the root tree. Member
manifests participate in the key. The declared root `postinstall` runs again on
an online restore so build outputs outside the dependency trees are regenerated
from the current checkout. Plug'n'Play does not use the `node_modules` cache.

The Node.js extension opts into the matching adapter's layout without replacing
its install entrypoint. It does not opt in when local workspace overrides may add
inputs outside the key. The pnpm adapter sets both `npm_config_store_dir` and
`pnpm_config_store_dir` for compatibility across pnpm versions, and sets
`package_import_method=copy` under both prefixes so installed files are not
hardlinked into the store. The npm adapter does not set these variables.

The separately maintained `homeboy-extensions` repository needs a follow-up:
add `"download_cache": { "env": "COMPOSER_CACHE_DIR" }` to the composer
`package_managers` entry, and `"download_cache": { "env": "npm_config_cache" }`
to the npm entry for hydration outside the automatic Unix gate mapping.

## Declared download credentials

A package-manager entry may also declare:

```json
"download_auth": { "env": "EXAMPLE_DOWNLOAD_AUTH", "file": ".config/example/auth.json", "as": "content" }
```

Like `download_cache`, this applies only during isolated gate dependency
hydration (including reusable-state assessment). The source resolves against
the runner's real HOME, before subprocess HOME/XDG isolation, not the gate HOME.
`as: content` injects UTF-8 file contents; `as: path` injects the absolute source
path. Homeboy never copies the file into the gate HOME. Path mode gives the tool
access to the original file, not a read-only copy; tools must not mutate it.

`env` must be an environment-variable name. `file` must be a nonempty relative
path with only normal components (no absolute paths, `..`, or symlinks), naming
a regular file owned by the runner user. Invalid or unreadable sources fail
closed with a generic error, without file contents. A missing file is not an
error: hydration proceeds without the automatic mapping and records
`download_auth: { "EXAMPLE_DOWNLOAD_AUTH": "unavailable" }`.

Explicit `--gate-env` / `--gate-env-from` values win, even if the declared file
is missing. Evidence records only the env name and absolute source path, or
`operator_override`. Credential values are registered with the hydration's
secret-aware redaction policy: command stdout/stderr, structured progress, and
serialized outcome strings are scrubbed. File contents (including JSON string
values) are treated as secrets in both modes. Operator overrides are also secret.
No process-global environment or redaction state is modified.

### homeboy-extensions follow-up

Add these exact fields to the respective `package_managers` entries (alongside
the cache declarations above):

- composer: `"download_auth": { "env": "COMPOSER_AUTH", "file": ".config/composer/auth.json", "as": "content" }`
- npm: `"download_auth": { "env": "NPM_CONFIG_USERCONFIG", "file": ".npmrc", "as": "path" }`

The npm mapping is appropriate when the runner's `.npmrc` carries download
authentication. It exposes the whole declared configuration to npm; use only a
runner-managed file intended for dependency setup.
