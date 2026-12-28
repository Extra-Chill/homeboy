# `homeboy config`

Manage global Homeboy configuration stored under the OS config directory as `~/.config/homeboy/homeboy.json`.

## Overview

The `homeboy config` command provides access to global configuration that controls default behaviors across all Homeboy operations. If no `homeboy.json` file exists, built-in defaults are used automatically.

## Subcommands

### `homeboy config show`

Display the current configuration (merged built-in defaults + file overrides).

```bash
homeboy config show              # Show merged config
homeboy config show --builtin    # Show only built-in defaults
homeboy config get retention
homeboy config get retention.reconstructable_artifact_reserve_bytes
homeboy config show /notifications/default_transport
homeboy config show --builtin /defaults/deploy/scp_flags
```

`config get` is the read alias for `config show`. Passing a dotted path or JSON
pointer returns only that effective value, its canonical pointer, and its owning
source — reading one configured value does not require a JSON parser. File-backed
values include the `homeboy.json` path; values supplied by defaults report
`"builtin"`. Pointer reads apply the same secret redaction as a full config read.
Keys that themselves contain dots (hostnames) still use a JSON pointer.

An unscoped `config show` elides the multi-line
`defaults.install_methods.source.upgrade_command` script so
settings like `agent_task`, `notifications`, and `placement` aren't buried
in install/upgrade shell programs. The elided entry names the exact pointer
to read for the full script — e.g. `homeboy config show
/defaults/install_methods/source/upgrade_command`.

### `homeboy config set`

Set a configuration value at a JSON pointer path. Creates `homeboy.json` if it doesn't exist.

```bash
homeboy config set [--string] <pointer> <value>
```

By default, `<value>` is parsed as JSON so arrays, objects, booleans, numbers, and `null` keep their native types. Use JSON string quoting like `'"codex"'`, or pass `--string` when you want Homeboy to store the provided value as a literal string.

A pointer the config model does not know fails with `Unknown config key <pointer>` and writes nothing. When the save drops or rewrites retired keys still present in `homeboy.json`, the output lists them in `retired_keys`.

**Examples:**

```bash
# Remove legacy SCP protocol flag
homeboy config set /defaults/deploy/scp_flags '[]'

# Add a custom version file pattern
homeboy config set /defaults/version_candidates/4 '{"file": "VERSION", "pattern": "(\\d+\\.\\d+\\.\\d+)"}'

# Change local file permissions
homeboy config set /defaults/permissions/local/file_mode '"g+r"'

# Store copied run artifacts in a repo- or agent-readable directory
homeboy config set /artifact_root '"~/Developer/.homeboy-artifacts"'

# Select a transport discovered with `homeboy extension list` for route-less operations
homeboy config set /notifications/default_transport '"<transport-id>"'

# Apply environment to every gh subprocess for a GitHub Enterprise host
homeboy config set /github_hosts/github.example.com/env/HTTPS_PROXY '"socks5://127.0.0.1:8080"'

# Set an extension string setting without JSON quoting
homeboy config set /settings/wp_sample-runtime_provider codex --string
```

### `homeboy config remove`

Remove a configuration value at a JSON pointer path.

A pointer that the config model no longer knows but that is still in `homeboy.json` is a retired key: Homeboy saves the normalized config, which drops it, and reports `retired: true`. A pointer that is absent from both still fails with "Key not found".

```bash
homeboy config remove <pointer>
```

**Example:**

```bash
# Remove a custom version candidate
homeboy config remove /defaults/version_candidates/4
```

### `homeboy config reset`

Delete `homeboy.json` and restore to built-in defaults.

```bash
homeboy config reset
```

### `homeboy config path`

Show the path to `homeboy.json` and whether it exists.

```bash
homeboy config path
```

## Configuration Schema

```json
{
  "artifact_root": null,
  "notifications": {
    "default_transport": "<transport-id>"
  },
  "github_hosts": {
    "github.example.com": {
      "env": {
        "HTTPS_PROXY": "socks5://127.0.0.1:8080"
      }
    }
  },
  "defaults": {
    "install_methods": {
      "homebrew": {
        "path_patterns": ["/Cellar/", "/homebrew/"],
        "upgrade_command": "brew update && brew upgrade homeboy",
        "list_command": "brew list homeboy"
      },
      "source": {
        "path_patterns": ["/target/release/", "/target/debug/"],
        "upgrade_command": "set -e\n. \"$HOME/.cargo/env\"\ncargo build --release"
      },
      "binary": {
        "path_patterns": ["/bin/homeboy", "homeboy.exe"]
      }
    },
    "version_candidates": [
      { "file": "Cargo.toml", "pattern": "version\\s*=\\s*\"(\\d+\\.\\d+\\.\\d+)\"" },
      { "file": "package.json", "pattern": "\"version\"\\s*:\\s*\"(\\d+\\.\\d+\\.\\d+)\"" },
      { "file": "composer.json", "pattern": "\"version\"\\s*:\\s*\"(\\d+\\.\\d+\\.\\d+)\"" },
      { "file": "style.css", "pattern": "Version:\\s*(\\d+\\.\\d+\\.\\d+)" }
    ],
    "deploy": {
      "scp_flags": ["-O"],
      "artifact_prefix": ".homeboy-",
      "default_ssh_port": 22
    },
    "permissions": {
      "local": {
        "file_mode": "g+rw",
        "dir_mode": "g+rwx"
      },
      "remote": {
        "file_mode": "g+w",
        "dir_mode": "g+w"
      }
    }
  }
}
```

## Configurable Behaviors

### Artifact Root

Controls where Homeboy copies persisted run artifacts from commands such as `bench`, `trace`, and `observe`.

- `artifact_root`: Optional directory path for copied artifacts. Defaults to an `artifacts` subdirectory under the machine-local data directory.
- CLI override: `homeboy --artifact-root <dir> ...`
- Environment override: `HOMEBOY_ARTIFACT_ROOT=<dir>`
- Config override: `homeboy config set /artifact_root '"~/Developer/.homeboy-artifacts"'`

Precedence is CLI flag, then environment variable, then global config, then the built-in default.

### GitHub App publication

Set `/github_app` to an object with `app_id`, `private_key_path`, and optional
`installation_id` for Cook publication as an app instead of ambient `gh`.
See [GitHub App publication](../github-app-publication.md) for key storage,
requester attribution, fallback behavior, and required merge protection.

### GitHub Hosts

Controls environment variables Homeboy adds to `gh` and remote-capable Git subprocesses for repositories on a specific host.

- `github_hosts.<hostname>.env`: Environment variables applied when the component remote host matches `<hostname>`. Operators can select HTTPS rewrite, proxy, and credential-helper settings here (for example `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_*` / `GIT_CONFIG_VALUE_*`). Credentials stay helper-owned and are not copied into command diagnostics.
- `github_hosts.<hostname>.proxy`: Convenience value for `HTTPS_PROXY`.
- Component-owned `github.hosts.<hostname>` config overrides global `github_hosts.<hostname>` values.
- Matching is host-scoped: unrelated remotes keep their default transport.
- Git receives these values as process environment for fetch, push, pull, ls-remote, and `worktree add` (which may lazily fetch missing objects in a partial clone). Persistent Git config and stored remote URLs are not mutated.
- `GH_HOST` is derived from the repository host for `gh` and is not accepted from config.

### Install Methods

Controls how Homeboy detects installation method and upgrades itself:

- `path_patterns`: Strings to match in the executable path
- `upgrade_command`: Shell command to run for upgrades (`homebrew` and `source` only; `binary` always runs the canonical `homeboy-installer.sh` in stage-only mode and ignores any configured command)
- `list_command`: Optional command to verify installation (Homebrew only)

### Version Candidates

List of files and regex patterns for auto-detecting version files:

- `file`: Filename to look for (e.g., `Cargo.toml`)
- `pattern`: Regex with capture group for version string

### Deploy Settings

- `scp_flags`: Flags passed to SCP (default: `["-O"]` for legacy protocol compatibility)
- `artifact_prefix`: Prefix for temporary deployment artifacts (default: `.homeboy-`)
- `default_ssh_port`: Default SSH port (default: `22`)

### Permissions

File permission modes applied during build and deploy:

- `local.file_mode`: chmod mode for local files before build
- `local.dir_mode`: chmod mode for local directories before build
- `remote.file_mode`: chmod mode for deployed files
- `remote.dir_mode`: chmod mode for deployed directories

## JSON Output

All subcommands return JSON in the standard envelope format:

```json
{
  "success": true,
  "data": {
    "command": "config.show",
    "config": { ... }
  }
}
```

## Related

- [upgrade](upgrade.md) - Uses install_methods configuration
- [release](release.md) - Uses version_candidates configuration
- [deploy](deploy.md) - Uses deploy and permissions configuration
