# WordPress Multisite E2E Rig

This portable Homeboy rig boots a disposable path-based WordPress multisite in
WP Codebox. Its synthetic fixture creates a main site plus `/alpha/` and
`/beta/`, network-activates a network-only plugin, and verifies shared user
identity, isolated site options/content, shared network state, anonymous browser
access, authenticated cross-site navigation, console/page errors, assertions,
screenshots, and browser evidence artifacts.

The rig composes existing ownership boundaries: Homeboy installs and runs the
package, the WordPress extension supplies WordPress-specific fixture composition,
and WP Codebox owns Playground, browser automation, runtime policy, and evidence.

## Install And Validate

From a homeboy-extensions checkout:

```bash
homeboy rig install ./wordpress/rigs/wordpress-multisite-e2e
homeboy rig show ./wordpress/rigs/wordpress-multisite-e2e/rig.json --resolved
homeboy rig check ./wordpress/rigs/wordpress-multisite-e2e --static
homeboy rig check ./wordpress/rigs/wordpress-multisite-e2e --static --all
homeboy rig check wordpress-multisite-e2e
```

Run the real disposable network integration:

```bash
HOMEBOY_ARTIFACT_ROOT="$PWD/artifacts/wordpress-multisite-e2e" \
  homeboy rig up wordpress-multisite-e2e
```

To verify against an unreleased WP Codebox checkout, use an explicit executable
override without changing committed config:

```bash
HOMEBOY_WP_CODEBOX_BIN=/path/to/wp-codebox/packages/cli/dist/index.js \
HOMEBOY_ARTIFACT_ROOT="$PWD/artifacts/wordpress-multisite-e2e" \
  homeboy rig up wordpress-multisite-e2e
```

## Retrieve Run Evidence

For an observed `rig up`, WP Codebox writes to a fresh subdirectory of
`HOMEBOY_ARTIFACT_ROOT` (or the default rig artifact directory). Homeboy retains
that directory as `wp_codebox_bundle` on success or failure whenever WP Codebox
produces files. Start with `manifest.json`, whose schema is
`wp-codebox/recipe-run-artifact-pointer/v1`; runtime logs, diagnostics, and
provenance stay together in the bundle. Dry runs do not register a bundle.

Use the enclosing Homeboy run ID to list or pull the bundle:

```bash
homeboy runs artifacts <run-id> --kind wp_codebox_bundle
homeboy runs artifacts <run-id> --pull
```

Registration does not replace a failing WP Codebox exit code. Homeboy reports
that code on the failed pipeline step.

## Consumer Configuration

The runner reads the WordPress extension's existing `HOMEBOY_SETTINGS_JSON`
settings. Consumers do not edit the rig:

- `wordpress_runtime_blueprint` adds ordinary WordPress blueprint setup while
  the rig ensures `enableMultisite` remains present.
- `wp_codebox_extra_plugins` mounts consumer plugins/components.
- `wp_codebox_extra_themes` mounts immutable local theme checkouts readonly.
  Entries use `{source,slug,activate?,metadata?}`; sources must be absolute paths
  to directories with a non-empty `style.css` `Theme Name` header in the first
  8 KB. Standalone themes need a WordPress-supported index template; child themes
  need their standalone parent in the same mount list. At most one theme may be
  active, and supplied metadata remains in WP Codebox recipe evidence.
- `wp_codebox_dependency_overlays` forwards existing WP Codebox Composer package
  overlays for replacing a consumer plugin's bundled dependency from an
  immutable checkout.
- `wordpress_multisite_synthetic_fixture` defaults to `true` for the rig's
  alpha/beta self-test. Set it to `false` when consumer prepare, scenario, and
  post steps own the complete network topology and journey.
- `wordpress_runtime_prepare_steps` adds seed/setup recipe steps.
- `wordpress_runtime_workloads` runs consumer workloads through
  `wordpress.bench` after network setup.
- `wordpress_runtime_workload_plugin_slug` selects the mounted plugin that owns
  configured workloads. It defaults to the synthetic fixture only while that
  fixture is enabled and is required for consumer-owned topology workloads.
- `wp_codebox_scenario_manifests` adds inline or file-backed browser journeys.
- `wordpress_runtime_post_steps` adds final assertions or evidence steps.
- `wordpress_runtime_version` pins the disposable WordPress version.
- `wordpress_runtime_php_version` pins the rig's WP Codebox PHP runtime using a
  supported `major.minor` value such as `8.4`.

Example:

```bash
HOMEBOY_SETTINGS_JSON='{
  "wp_codebox_extra_plugins": [
    {"source":"/absolute/path/to/plugin","slug":"plugin-under-test","activate":true}
  ],
  "wp_codebox_extra_themes": [
    {
      "source":"/absolute/path/to/theme",
      "slug":"theme-under-test",
      "activate":true,
      "metadata":{"provenance":{"revision":"full-immutable-revision"}}
    }
  ],
  "wordpress_runtime_php_version":"8.4",
  "wordpress_runtime_prepare_steps": [
    {"command":"wordpress.wp-cli","args":["command=option update fixture_ready yes --url=http://localhost/alpha/"]}
  ],
  "wp_codebox_scenario_manifests": ["/absolute/path/to/browser-journey.json"]
}' homeboy rig up wordpress-multisite-e2e
```

Use absolute consumer paths when a package is installed from another checkout.
WP Codebox validates and executes all supplied recipe steps with its normal
runtime policy and artifact handling.

The active theme becomes `WP_DEFAULT_THEME` for sites created later in the
workflow, and the rig switches all sites that exist after its network seed. This
contract is specific to `wordpress-multisite-e2e`: the canonical WP Codebox bench
builder does not currently expose PHP runtime selection.

## Boundary

This rig covers native path-based Playground multisite at the canonical
`http://localhost` origin. It does not claim mapped-subdomain, mapped-domain, or
cross-domain-cookie parity. Those topologies require a separate runtime that can
faithfully model DNS, origins, TLS, and browser cookie boundaries.
