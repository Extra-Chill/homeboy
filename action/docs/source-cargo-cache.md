# Source Cargo cache reuse (#545)

The source resolver tries an exact compatibility/lock/tree key, then a
compatibility/lock prefix, then compatibility with any lock. Cargo validates
restored artifacts before use. Compiler, profile, flags, Cargo configuration,
source location and runner image remain compatibility boundaries.

The composite action and reusable CI restore on every ref and save after a
successful build unless the exact key already hit. PR saves are kept: a PR's
later pushes restore its own merge-ref cache, and the consumer CI is PR-only,
so a default-branch-only save would write nothing today. Merge-ref caches
still cannot warm *other* PRs; that needs the default-branch seeding below.

## Consumer follow-up: Extra-Chill/homeboy

The consumer workflows use different source build configurations:

- `.github/workflows/release-control-binary.yml` (called for fresh releases and
  recovery): Ubuntu 22.04, Rust 1.95.0, dev profile for the internal control
  binary only, canonical resolver pinned at
  `8194050639aeb51728460051884f183aa74eade5`. The resolver keys on the
  profile and the build's overrides: no debug info or incremental state, and
  debug assertions and overflow checks off to match release behavior. The
  uploaded executable comes from the target's `debug/` directory; published
  platform binaries are built separately.
- `.github/workflows/ci.yml`: PR-only (plus workflow dispatch), source `.`,
  default release profile and stable Rust through reusable CI on ubuntu-latest.
- Release planning and quality gates normally use one pinned published driver;
  their source fallback uses the **dev** profile in a separate target directory.

The control build and PR CI use separate cache keys and restore prefixes.
Runner `ImageOS`, compiler, profile and profile overrides are compatibility
boundaries. Do not remove the image/compiler boundary merely to force a hit:
older release consumers require the Ubuntu 22.04 GLIBC baseline.

To seed shared PR-compatible caches without changing the release ABI, add a
push trigger for the default branch to the consumer CI workflow so its binary
preparation runs with the same inputs, runner and toolchain as PR CI. Update
its action/workflow pins to this change. Alternatively run the existing CI
workflow_dispatch on the default branch to seed a compatible entry. Keep the
release control binary's older-runtime build separate. This repository cannot change
those consumer workflow files or their pinned action revisions.

This is a partial fix: the restore fallback and redundant-save skip are
implemented and tested here; cross-PR reuse needs that consumer update.
Also, `Cargo.toml` is currently hashed as configuration, so releases that change
its workspace version still change compatibility even with the broader lock
fallback. Normalizing that manifest requires distinguishing dependency/profile
changes from version-only changes and is not implemented here.
