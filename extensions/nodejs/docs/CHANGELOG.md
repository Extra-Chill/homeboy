# Changelog

All notable changes to the **nodejs** extension will be documented in this file.

## [3.9.20] - 2026-11-30

### Fixed
- install all local workspace dependency overrides in one npm install

## [3.9.19] - 2026-11-30

### Fixed
- install locked dependencies before linting checkouts without node_modules

## [3.9.18] - 2026-11-30

### Fixed
- allow declared local_workspace_dependencies in file: dependency preflight

## [3.9.17] - 2026-11-29

### Fixed
- share workspace build locks across worker TMPDIRs

## [3.9.16] - 2026-11-29

### Fixed
- synchronize flaky lifecycle and workspace lock tests

## [3.9.15] - 2026-11-28

### Fixed
- use the review quality-gate commands

## [3.9.14] - 2026-11-23

### Fixed
- fail clearly on missing shared helper, unresolved WordPress source, and zero-test suites

## [3.9.13] - 2026-11-18

### Changed
- rolling npm/composer download cache and audit-free hydration installs

## [3.9.12] - 2026-11-18

### Fixed
- apply local workspace dependencies before consumer lifecycle and prepare steps

## [3.9.11] - 2026-11-15

### Fixed
- lock workspace package component builds against concurrent consumer builds

## [3.9.10] - 2026-11-15

### Fixed
- serialize local workspace dependency builds per source directory

## [3.9.9] - 2026-11-09

### Changed
- Declare playwright-browsers and add --gate-file

## [3.9.8] - 2026-11-09

### Added
- Declare the `playwright-browsers` gate host tool using the Linux default browser cache at `HOME/.cache/ms-playwright`.

## [3.9.7] - 2026-11-06

### Changed
- Declare bundled Composer and npm download auth

## [3.9.6] - 2026-11-06

### Changed
- Declare bundled dependency adapter download caches

## [3.9.5] - 2026-11-02

### Fixed
- Fix Node dependency reuse and honor Cook’s hydration opt-out

## [3.9.4] - 2026-11-02

### Fixed
- declare the nodejs build cache where builds read it; keep dependency failure output

## [3.9.3] - 2026-11-02

### Fixed
- resolve npm workspace roots for member dependency hydration and release

## [3.9.2] - 2026-11-02

### Fixed
- skip npm publishing for private packages

## [3.9.1] - 2026-11-01

### Fixed
- strip ANSI before parsing test runner summaries

## [3.9.0] - 2026-11-01

### Added
- content-keyed package cache shared by build, deploy and release

## [3.8.8] - 2026-11-01

### Changed
- build each package once per clean commit and skip installed tarballs

## [3.8.7] - 2026-11-01

### Fixed
- share the local workspace deps helper from the collection scripts/lib

## [3.8.6] - 2026-11-01

### Fixed
- keep extension and desktop releases published and off GitHub latest

## [3.8.5] - 2026-11-01

### Fixed
- apply local_workspace_dependencies after dependency installs

## [3.8.4] - 2026-10-31

### Fixed
- parse node --test spec reporter summaries

## [3.8.3] - 2026-10-25

### Changed
- Declare every structured sidecar the runners read

## [3.8.2] - 2026-10-24

### Fixed
- write timeline and assertion fields in the shape core parses

## [3.8.1] - 2026-10-21

### Fixed
- resolve engines.node to the newest LTS the range admits

## [3.8.0] - 2026-10-14

### Added
- declare workloads.fuzz for the generic homeboy workload command (Extra-Chill/homeboy#15840)

## [3.7.8] - 2026-10-11

### Changed
- drop audit and refactor extension hooks (Extra-Chill/homeboy#15774)

## [3.7.7] - 2026-10-08

### Fixed
- inspect declared evidence read-only

## [3.7.6] - 2026-09-25

### Fixed
- authenticate npm publish with the runner's token or OIDC

## [3.7.5] - 2026-09-23

### Fixed
- report a component's Node runtime to Homeboy

## [3.7.4] - 2026-09-08

### Fixed
- retain bounded redacted failure context

## [3.7.3] - 2026-09-06

### Fixed
- declare package fuzz workload

## [3.7.2] - 2026-08-30

### Fixed
- skip lifecycle scripts during status

## [3.7.1] - 2026-08-30

### Added
- merge project release artifacts
- add extension discovery composition metadata
- pass bench workload context
- declared local-workspace dependency overrides with peer dedup
- add trace workload helper
- add package script bench helper
- share browser result shapes
- add typed workload setting helpers
- add workload utility helpers
- add invocation runtime helper
- consume manifest changed-test routing
- summarize browser trace bottlenecks
- declare ci reproduction profiles
- declare structured sidecar capabilities
- add declarative browser interactions
- add browser profile diff helpers
- add browser performance profiler
- declare lockfile_paths for autofix drift resolution
- add post-write validate and format scripts
- preserve bench scenario metadata
- add HTTP probe status history
- add trace probe helpers
- discover extra trace workloads
- add trace observation helpers
- add trace runner support
- allow bench workloads to return custom metrics
- support list-only scenario discovery
- run rig-declared extra workloads
- bench/test/lint/build runners

### Changed
- Converge nodejs runners and revive nine dead smokes
- Declare settings runtime helpers
- Single-source the settings helper on Homeboy core
- gate pull requests on every extension's declared self_checks
- drop retired manifest keys and dead validate scripts
- share runner sidecar adapter loading
- Add an extension-owned Playwright browser utility
- Support standalone Node bench workloads
- Resolve nodejs browser helpers locally
- Declare source sync excludes in manifests
- Declare extension tool diagnostics
- Add Node.js fuzz runner capability
- Test nodejs helper packaged shared assets
- Allow npm deps hydration without lockfile
- Harden nodejs deps lockfile errors
- Add nodejs deps provider contract
- Converge shell runners on shared harness
- Consolidate runtime helper smoke coverage
- Remove dead compatibility checks
- Declare extension contract producers
- drop dead per-language runtime helper shims
- Single-source shared shell runner libs to top-level scripts/lib
- Declare Node.js bench env setting
- Detect pnpm workspace roots for dependency installs
- Add generic seams for WordPress runtime backends
- Quarantine remaining Codebox runtime surfaces
- Decouple WordPress agent runtime selection
- Add deferred-init browser evidence helper
- Normalize browser bench workload results
- Add visual parity workload helper
- Add browser bench result helper
- Package project script helper with Node extension
- Share runtime helper fallbacks
- Add Node trace reporter helpers
- route fix results through typed sidecars
- use typed sidecar writer APIs
- Normalize extension fix result capture
- Use shared runner prelude in extension runners
- Add shared command capture helper
- Add generic settings accessors
- Add generic node trace bridge helpers
- Add browser page scenario bench helper
- Add Node.js bench artifact helpers
- Add generic project script helpers
- Use core sidecar helpers in non-WP runners
- share bash version preflight
- use shared Homeboy helpers
- purge runtime extensions, scope repo to project-type primitives

### Fixed
- support npm shrinkwrap lockfiles
- declare fuzz runtime helper
- honor runtime settings helper for fuzz
- share Playwright browser cache with runtimes
- do not run TypeScript tests with bare node --test
- forward workload progress
- Fix #2226: retire Homeboy compat surfaces
- Fix nested Node.js fuzz workloads
- Fix nodejs dev overlay browser result helper
- Fix nodejs helper symlinked extension parent
- Fix nodejs helper dev-overlay shared scripts path
- Fix Node.js project ecosystem adapter id
- keep project script helpers extension-owned
- remove shared core helper fallbacks
- prefer runtime helpers in extension wrappers
- publish lab bench artifact links
- surface node bench warning result counts
- consume core bash preflight helper
- expose helper discovery for Node workloads
- keep runner prelude self-contained
- install node deps for clean runner snapshots
- enrich node test failure sidecar
- enrich node lint findings sidecar
- record redirect locations in node trace probes
- route targeted test args
- preserve Nx Vitest timeout context
- run selected changed tests
- preserve bench artifacts
- allow disabling bench warmup
- import list-mode bench file helpers
- adopt shared resolve context
- run build runner under bash

## [2.2.0] - 2026-03-21

### Added
- independent component versioning and continuous release for each extension
- add cleanup_paths to wordpress, nodejs, and rust modules

### Changed
- Add audit config to Node.js extension (feature_patterns, labels, doc_targets)
- rename modules to extensions across repo
- migrate all module manifests to grouped capability structure
- convert module configs to snake_case keys
- Initial commit

### Fixed
- seed changelogs with current versions for homeboy release
- fixing bugs and updating things

## [2.1.0] - 2026-03-21

### Added
- Initial independent component release
