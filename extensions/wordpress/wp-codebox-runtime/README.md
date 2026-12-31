# WP Codebox Runtime Integration

This package contains shared adapters for direct WP Codebox operations used by
the WordPress extension. It is not a Homeboy agent-task provider.

The supported surface covers runtime contract discovery, version selection,
readiness, runtime profiles, artifacts, and result normalization. WordPress
sandbox, browser, preview, fuzz, WP-CLI, and artifact workflows invoke WP
Codebox's public runtime contracts directly.

## CLI Resolution

CLI resolution uses exact configured pins in this order:
`HOMEBOY_WP_CODEBOX_BIN`, `WP_CODEBOX_BIN`,
`HOMEBOY_SETTINGS_WP_CODEBOX_BIN`, and configured runtime settings. A configured
pin must name a usable executable. With no configured pin, a present managed
cache is selected, followed by `PATH`.

Managed source builds check the browser preview contract in the runtime
descriptor and record that capability, the source Git revision, and the CLI
SHA-256 in `.homeboy-runtime-identity.json`. Source preflight verifies the record
instead of probing the descriptor and rejects an invalid record. Managed release
setup records the checked capability and CLI SHA-256 alongside the version and
distribution digest in `managed-release-identity.json`. Setup checks the live
descriptor once to add the proof to an already-current release with an older
record. Release preflight skips the descriptor only when the record matches the
observed version, CLI hash, and required capability. Unmanaged commands and
releases without a matching record still check the live descriptor, as do
operations that need its contents.
The WordPress extension manifest owns the minimum supported WP Codebox version.

## Installed Layout

This package ships inside the WordPress extension at `wp-codebox-runtime/`.
Checkout and installed copies use the same in-extension paths.
