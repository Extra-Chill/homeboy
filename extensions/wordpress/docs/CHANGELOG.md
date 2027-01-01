# Changelog

All notable changes to the **wordpress** extension will be documented in this file.

## [4.6.2] - 2027-01-01

### Changed
- run standalone PHP smokes in parallel

## [4.6.1] - 2026-12-31

### Changed
- balance parallel PHPUnit sandboxes by recorded test times

## [4.6.0] - 2026-12-31

### Added
- apply formatting fixes instead of failing the attempt

## [4.5.5] - 2026-12-31

### Changed
- make parallel PHPUnit sandboxes give the serial verdict

## [4.5.4] - 2026-12-31

### Fixed
- run PHPUnit in one sandbox unless a project opts in

## [4.5.3] - 2026-12-31

### Changed
- run a gate's PHPUnit files in parallel sandboxes

## [4.5.2] - 2026-12-31

### Changed
- trust the managed WP Codebox build record instead of a 16 s probe

## [4.5.1] - 2026-12-31

### Changed
- reuse the PHPUnit file list instead of booting WordPress for it

## [4.5.0] - 2026-12-28

### Added
- let self-pinning themes opt in to the release layout

## [4.4.7] - 2026-12-28

### Fixed
- keep PHPStan running past WPINC guards

## [4.4.6] - 2026-12-27

### Fixed
- let concurrent setups write their overrides safely

## [4.4.5] - 2026-12-27

### Fixed
- support direct installs on WordPress Studio

## [4.4.4] - 2026-12-27

### Fixed
- a base that could not be measured is not reported as red

## [4.4.3] - 2026-12-25

### Fixed
- classify WP Codebox runtime download failures as infrastructure

## [4.4.2] - 2026-12-25

### Fixed
- use plugins that need nothing from Composer as they are

## [4.4.1] - 2026-12-25

### Fixed
- pin WP Codebox v0.64.1

## [4.4.0] - 2026-12-25

### Added
- run a theme's own PHPUnit suite

## [4.3.13] - 2026-12-24

### Fixed
- hydrate standalone smoke dependencies and keep failure causes

## [4.3.12] - 2026-12-23

### Fixed
- run the full suite when a changed file may affect tests

## [4.3.11] - 2026-12-23

### Fixed
- run the full suite when a build manifest changes

## [4.3.10] - 2026-12-22

### Fixed
- pin WP Codebox v0.62.3

## [4.3.9] - 2026-12-22

### Fixed
- send failing tests to the next attempt despite an earlier setup error

## [4.3.8] - 2026-12-22

### Fixed
- fail when an analyzer cannot start and show why

## [4.3.7] - 2026-12-22

### Fixed
- honor ordered .buildignore includes in packages

## [4.3.6] - 2026-12-21

### Fixed
- prefer bundled WP-CLI in standalone PHP smokes

## [4.3.5] - 2026-12-20

### Changed
- Internal improvements

## [4.3.4] - 2026-12-20

### Changed
- plan dependency setup without running providers

## [4.3.3] - 2026-12-17

### Changed
- seed a persistent runner Git mirror for thin transfers and record materialization retries

## [4.3.2] - 2026-12-16

### Fixed
- retry and verify release asset uploads

## [4.3.1] - 2026-12-13

### Fixed
- run standalone smokes with the bundled WP-CLI

## [4.3.0] - 2026-12-12

### Added
- one-line status, plain capacity blockers, list limit, raw runner exec

## [4.2.3] - 2026-12-12

### Fixed
- hydrate sibling validation dependencies before host smokes

## [4.2.2] - 2026-12-11

### Fixed
- operator can publish a gate_failed Cook with recorded override evidence

## [4.2.1] - 2026-12-08

### Fixed
- resolve phpcs.xml.dist refs relative to the ruleset file

## [4.2.0] - 2026-12-06

### Added
- infer package-scoped Cook test gates

## [4.1.3] - 2026-12-06

### Fixed
- let project PHPUnit bootstraps load the target plugin

## [4.1.2] - 2026-12-06

### Fixed
- never downgrade a managed release symlink on a failed release-layout precondition

## [4.1.1] - 2026-12-05

### Changed
- host-owned /placement/local policy replaces per-feature local_execution keys

## [4.1.0] - 2026-12-05

### Added
- enable WP Codebox host shell for PHPUnit runs

## [4.0.2] - 2026-12-05

### Changed
- slim homeboy rig to its lifecycle commands
- delete the orphaned bench responsiveness sidecar chain

## [4.0.1] - 2026-12-04

### Changed
- serve bench controls as workload settings and drop dead HOMEBOY_BENCH_* inputs

## [4.0.0] - 2026-12-04

### Changed
- trace runs only as a workload kind
- move benchmarks onto the generic workload engine
- consolidate Homeboy commands under their owners
- make fuzz an extension-declared workload

### Fixed
- resume interrupted WP Codebox release downloads

## [3.58.18] - 2026-12-03

### Fixed
- install WP Codebox source from inside its checkout

## [3.58.17] - 2026-12-03

### Fixed
- tolerate slow WP Codebox version probes and report the real cause

## [3.58.16] - 2026-12-03

### Fixed
- reject non-object wp_config_defines and other object settings

## [3.58.15] - 2026-12-03

### Fixed
- pin WP Codebox v0.35.3

## [3.58.14] - 2026-12-03

### Fixed
- skip dependency reinstalls on unchanged setup

## [3.58.13] - 2026-12-02

### Fixed
- use the component's own PHPUnit and versioned config in project bootstrap mode

## [3.58.12] - 2026-12-02

### Changed
- Internal improvements

## [3.58.11] - 2026-12-02

### Fixed
- mount git-subdirectory plugins with the repository root as WP Codebox sourceRoot

## [3.58.10] - 2026-12-02

### Fixed
- reuse locked WordPress dependencies in comparison checkouts

## [3.58.9] - 2026-12-02

### Fixed
- report skipped no-PHPUnit runs to core and keep undeclared test-*.php out of the inventory

## [3.58.8] - 2026-12-02

### Fixed
- detect WP Codebox release artifacts from the release instead of a platform list

## [3.58.7] - 2026-12-02

### Fixed
- only treat test-*.php as PHPUnit when a PHPUnit config declares it

## [3.58.6] - 2026-12-01

### Fixed
- surface WP Codebox recipe validation errors and reject theme validation dependencies

## [3.58.5] - 2026-11-30

### Fixed
- package frontend outputs written by npm prepare or left unchanged on rebuild

## [3.58.4] - 2026-11-30

### Fixed
- reuse diagnosticDedupeKey for baseline comparison identity

## [3.58.3] - 2026-11-30

### Fixed
- package nested frontend build outputs and fail on missing block assets

## [3.58.2] - 2026-11-29

### Changed
- drop duplicate fuzz result envelope and source fuzz schema IDs from core contract export

## [3.58.1] - 2026-11-29

### Fixed
- remove synthetic fuzz artifact shim so required-artifact gates use real evidence

## [3.58.0] - 2026-11-29

### Added
- add baseline comparison report to fixture workload matrix

## [3.57.9] - 2026-11-29

### Fixed
- register multisite E2E bundles on success and failure

## [3.57.8] - 2026-11-29

### Changed
- cover Requires Plugins header through the generated PHPUnit recipe

### Fixed
- honor explicit WP Codebox source roots in fuzz runs
- restore a clean JavaScript lint baseline

## [3.57.7] - 2026-11-29

### Fixed
- keep untracked files out of release ZIPs

## [3.57.6] - 2026-11-29

### Fixed
- isolate test harnesses from release PHPStan analysis

## [3.57.5] - 2026-11-29

### Fixed
- validate shipped scripts and restore release coverage

## [3.57.4] - 2026-11-29

### Fixed
- canonicalize ESLint paths and reject invalid baseline measurements
- treat in-worktree monorepo siblings as current validation dependencies
- resolve component-owned PHPUnit for host suites; skip inferred suites without one

## [3.57.3] - 2026-11-28

### Fixed
- run standalone PHPUnit suites on the host

## [3.57.2] - 2026-11-28

### Fixed
- make PHPStan API stubs smoke self-contained

## [3.57.1] - 2026-11-28

### Fixed
- keep lockless Composer hydration from dirtying release worktrees

## [3.57.0] - 2026-11-28

### Added
- publish named helper discovery contract

### Fixed
- use the review quality-gate commands
- update Composer prepare smoke runtime context
- select the canonical plugin entrypoint for packaging
- provide standard streams to Playground host smokes

## [3.56.8] - 2026-11-27

### Fixed
- converge WP Codebox caches to the extension release pin

## [3.56.7] - 2026-11-26

### Fixed
- share the host Composer download cache into isolated gate homes
- collect all managed PHPUnit suite counts in gate sidecars

## [3.56.6] - 2026-11-24

### Fixed
- fail closed when a test/bench DB target is not the provisioned database

## [3.56.5] - 2026-11-23

### Fixed
- fail clearly on missing shared helper, unresolved WordPress source, and zero-test suites

## [3.56.4] - 2026-11-19

### Fixed
- keep full-suite failures when WP Codebox PHPUnit reports into the shared sidecar

## [3.56.3] - 2026-11-19

### Fixed
- bind PHPUnit method failures to file-granular WordPress test units

## [3.56.2] - 2026-11-18

### Changed
- rolling npm/composer download cache and audit-free hydration installs

## [3.56.1] - 2026-11-18

### Fixed
- apply local workspace dependencies before consumer lifecycle and prepare steps

## [3.56.0] - 2026-11-17

### Added
- versioned release dirs with atomic symlink flip for archive installs

## [3.55.1] - 2026-11-17

### Fixed
- refresh WordPress FPM opcache inline after archive swap

## [3.55.0] - 2026-11-17

### Added
- collect PHP coverage for standalone suites with pcov

## [3.54.5] - 2026-11-15

### Fixed
- invalidate PHP-FPM opcache for each component after deploy swap

## [3.54.4] - 2026-11-11

### Fixed
- apply project components in dependency order

## [3.54.3] - 2026-11-02

### Fixed
- fail lint when PHP toolchain binaries are missing

## [3.54.2] - 2026-11-02

### Fixed
- keep the commit SHA out of production composer packages

## [3.54.1] - 2026-11-02

### Fixed
- exclude wp-config.php from Lab source snapshots

## [3.54.0] - 2026-11-01

### Added
- content-keyed package cache shared by build, deploy and release

## [3.53.19] - 2026-11-01

### Fixed
- share the local workspace deps helper from the collection scripts/lib

## [3.53.18] - 2026-11-01

### Fixed
- stop flushing the object cache on every deploy

## [3.53.17] - 2026-11-01

### Fixed
- keep extension and desktop releases published and off GitHub latest

## [3.53.16] - 2026-11-01

### Changed
- Delete the dead agent-runtimes, runtime-agent-ci and agent-task-contracts extension trees

## [3.53.15] - 2026-11-01

### Changed
- run composer and PHP lint once per build

## [3.53.14] - 2026-11-01

### Fixed
- apply local_workspace_dependencies after dependency installs

## [3.53.13] - 2026-10-31

### Changed
- root the reusable workflows, pin CI to the monorepo, add desktop CI and releases

## [3.53.12] - 2026-10-31

### Fixed
- respect validation dependencies' PHP floor in env detect and PHPStan

## [3.53.11] - 2026-10-31

### Fixed
- managed PHPUnit bootstrap honors activation order and extra plugins

## [3.53.10] - 2026-10-31

### Fixed
- pass the ESLint JSON report to node on stdin

## [3.53.9] - 2026-10-31

### Fixed
- resolve monorepo members for cloned validation dependencies

## [3.53.8] - 2026-10-30

### Fixed
- honor component scope exclusions in lint runners

## [3.53.7] - 2026-10-29

### Changed
- Reuse a built WP Codebox release before cloning its source

## [3.53.6] - 2026-10-26

### Fixed
- accept a commit-pinned WP Codebox build whose provenance ref is a branch name

## [3.53.5] - 2026-10-26

### Changed
- Reuse verified WP Codebox releases and reclaim superseded caches

## [3.53.4] - 2026-10-26

### Fixed
- report failing standalone PHP smokes as failed test IDs

## [3.53.3] - 2026-10-25

### Changed
- Declare every structured sidecar the runners read

## [3.53.2] - 2026-10-21

### Changed
- Drop ESLint's ignored-file notice from lint findings

## [3.53.1] - 2026-10-21

### Fixed
- give standalone-only components complete test evidence

## [3.53.0] - 2026-10-20

### Added
- discover tests/**/*-smoke.php by convention; homeboy.json lists only exceptions

## [3.52.3] - 2026-10-20

### Changed
- Delete the OpenCode agent runtime

## [3.52.2] - 2026-10-19

### Fixed
- declare test environments in homeboy.json settings; delete the test-manifest reader

## [3.52.1] - 2026-10-19

### Fixed
- run terminal actions in a non-login shell
- stage builds outside the component tree

## [3.52.0] - 2026-10-14

### Added
- declare workloads.fuzz for the generic homeboy workload command (Extra-Chill/homeboy#15840)

## [3.51.4] - 2026-10-13

### Fixed
- declare isolated_home_paths for WP Codebox runtime caches

## [3.51.3] - 2026-10-11

### Changed
- drop platform database and pinned-log manifest fields
- drop audit and refactor extension hooks (Extra-Chill/homeboy#15774)

## [3.51.2] - 2026-10-11

### Fixed
- verify staged Composer vendor from inside the staging tree

## [3.51.1] - 2026-10-11

### Fixed
- install Composer dependencies atomically so a failed setup keeps the working vendor

## [3.51.0] - 2026-10-11

### Added
- expose WordPress core source to standalone PHP smokes

## [3.50.7] - 2026-09-30

### Fixed
- skip workspace helper for empty schema defaults

## [3.50.6] - 2026-09-30

### Fixed
- drop vendor cache-plugin purges from generic post:deploy

## [3.50.5] - 2026-09-29

### Fixed
- stop PHPStan retry dropping findings when the run has no report

## [3.50.4] - 2026-09-27

### Fixed
- make Composer-installed WordPress plugin functions visible to PHPStan

## [3.50.3] - 2026-09-27

### Fixed
- exclude smoke-harness stand-ins from PHPStan discovery

## [3.50.2] - 2026-09-27

### Fixed
- detect a component's phpstan-wordpress include from active neon lines only

## [3.50.1] - 2026-09-25

### Fixed
- accept layout-sweep declarations inside core fuzz workload envelopes

## [3.50.0] - 2026-09-25

### Added
- run WP Codebox layout-sweep workloads through homeboy fuzz

## [3.49.2] - 2026-09-25

### Fixed
- fail a suite whose suite-owned changed-file scope executed zero tests

## [3.49.1] - 2026-09-23

### Fixed
- report locked Composer versions in deps status

## [3.49.0] - 2026-09-23

### Added
- provide the JS build toolchain (@wordpress/scripts) the way the extension already provides the PHP one

## [3.48.9] - 2026-09-23

### Fixed
- treat v-prefixed Composer versions as equal to bare versions

## [3.48.8] - 2026-09-22

### Fixed
- synthesize default PHPUnit suite for managed bootstrap with no config

## [3.48.7] - 2026-09-22

### Fixed
- decouple build tooling PHP interpreter from component floor
- remove the build staging tree instead of shipping it

## [3.48.6] - 2026-09-21

### Fixed
- refresh Composer dependencies transactionally

## [3.48.5] - 2026-09-19

### Fixed
- scope changed test files to the suites that declare them

## [3.48.4] - 2026-09-19

### Fixed
- keep the WordPress environment when a component sets its level

## [3.48.3] - 2026-09-17

### Fixed
- let isolated smokes opt out of the real-WordPress backend

## [3.48.2] - 2026-09-13

### Fixed
- expose canonical standalone dependency identities

## [3.48.1] - 2026-09-12

### Fixed
- resolve packaged result parser assets

## [3.48.0] - 2026-09-12

### Added
- give standalone smokes their declared dependency roots

## [3.47.2] - 2026-09-12

### Fixed
- keep changed scopes out of the wordpress smoke selection
- run manifest wordpress smokes in full suite

## [3.47.1] - 2026-09-10

### Changed
- Forward declared PHPUnit extra plugins

## [3.47.0] - 2026-09-10

### Added
- preload WP-CLI API for managed PHPUnit

## [3.45.9] - 2026-09-08

### Fixed
- rank runtime service provisioning failures above the ledger

## [3.45.8] - 2026-09-08

### Fixed
- partition full-repository lint by WordPress lint role

## [3.45.7] - 2026-09-08

### Fixed
- inventory and replay declared standalone PHP suites

## [3.45.6] - 2026-09-08

### Fixed
- select manifest-declared standalone PHP tests in full-suite runs

## [3.45.5] - 2026-09-07

### Fixed
- treat a behind-upstream WP Codebox checkout as advisory when the pinned commit matches

## [3.45.4] - 2026-09-07

### Fixed
- dump native MariaDB host diagnostics when readiness is not ready

## [3.45.3] - 2026-09-07

### Fixed
- read native MariaDB support from packageCapabilities

## [3.45.2] - 2026-09-07

### Fixed
- emit runtimes shape from env detector; fail on unresolved validation deps

## [3.45.1] - 2026-09-07

### Fixed
- default the Lint capability to the shipped PHPCS ruleset

## [3.45.0] - 2026-09-06

### Added
- ship the PHPCS ruleset as a consumer-consumable default

## [3.44.0] - 2026-09-06

### Added
- let a suite declare its own preload_files

## [3.43.2] - 2026-09-06

### Fixed
- do not infer suite runtime under managed bootstrap

## [3.43.1] - 2026-09-06

### Fixed
- infer a bootstrap's environment from code, not comments

## [3.43.0] - 2026-09-06

### Added
- let a component declare host-PHP versus sandboxed suites

## [3.42.0] - 2026-09-04

### Added
- support multiple named PHPUnit suites per component

## [3.41.6] - 2026-09-04

### Fixed
- select source install on platforms with no published wp-codebox artifact

## [3.41.5] - 2026-09-04

### Fixed
- distinguish absent wp-codebox provenance from a schema mismatch

## [3.41.4] - 2026-09-03

### Changed
- relocate direct codebox runtime modules
- use direct codebox fuzz requests

### Fixed
- keep codebox contracts out of eager exports
- repoint runtime selection consumers

## [3.41.3] - 2026-09-03

### Changed
- remove wp-codebox agent provider
- consolidate codebox runtime contracts

## [3.41.2] - 2026-09-03

### Fixed
- report structured counts for declared JavaScript test runs

## [3.41.1] - 2026-09-03

### Fixed
- enforce packaged eslint runtime
- hydrate packaged eslint runtime

## [3.41.0] - 2026-09-03

### Added
- publish additional package profiles

## [3.40.1] - 2026-09-02

### Fixed
- normalize fuzz artifact semantic roles
- promote nested fuzz evidence
- forward fuzz requests to nested workloads

## [3.40.0] - 2026-09-02

### Added
- forward fuzz execution requests

## [3.39.11] - 2026-08-31

### Changed
- Preserve rig package bench layout

## [3.39.10] - 2026-08-31

### Fixed
- allow bounded setup completion

## [3.39.9] - 2026-08-30

### Changed
- Handle canonical bench workload paths
- Preserve WordPress bench workload paths

## [3.39.8] - 2026-08-30

### Fixed
- Fix Homeboy runtime helper paths

## [3.39.7] - 2026-08-30

### Fixed
- expose Codebox bench failures

## [3.39.6] - 2026-08-30

### Fixed
- Fix slow WP Codebox descriptor preflight

## [3.39.5] - 2026-08-29

### Changed
- Converge WordPress runners and register 76 smokes

### Fixed
- stream codebox descriptor preflight

## [3.39.4] - 2026-08-29

### Changed
- Declare settings runtime helpers

## [3.39.3] - 2026-08-29

### Fixed
- forward benchmark scenario selection

## [3.39.2] - 2026-08-29

### Changed
- Single-source the settings helper on Homeboy core

## [3.39.1] - 2026-08-29

### Fixed
- cook homeboy-extensions

## [3.38.17] - 2026-08-29

### Fixed
- forward bench runtime mounts

## [3.38.16] - 2026-08-29

### Changed
- Declare WordPress readiness extension dependency

## [3.38.15] - 2026-08-29

### Fixed
- use canonical component id in codebox adapters

## [3.38.14] - 2026-08-25

### Fixed
- order the workspace fingerprint by path components

## [3.38.13] - 2026-08-25

### Fixed
- bind candidate SHA before build

## [3.38.12] - 2026-08-25

### Changed
- consolidate lint summary smoke

## [3.38.11] - 2026-08-25

### Changed
- consolidate PHP routing smokes

## [3.38.10] - 2026-08-25

### Changed
- consolidate PHPUnit selection smokes

## [3.38.9] - 2026-08-25

### Changed
- delegate source cache installs

## [3.38.8] - 2026-08-25

### Fixed
- bootstrap setup from extension source

## [3.38.7] - 2026-08-25

### Changed
- isolate WP Codebox resolver smokes

## [3.38.6] - 2026-08-24

### Fixed
- run declared full-suite PHP tests

## [3.38.5] - 2026-08-24

### Fixed
- resolve installed runtime selection shim

## [3.38.4] - 2026-08-24

### Changed
- cover installed runtime ownership
- own WP Codebox runtime selection

## [3.38.3] - 2026-08-24

### Fixed
- admit declared preview capability

## [3.38.2] - 2026-08-24

### Fixed
- align CI runtime preflight fixtures
- preflight fuzz and host smoke commands
- preflight public cli dispatch
- retain releases and preflight wrappers
- atomically promote verified runtimes
- protect cache readers during promotion
- atomically promote managed cache
- harden managed runtime updates
- preflight shell recipe runtimes
- preserve managed runtime provenance
- harden runtime selection identity
- verify managed preview runtime

## [3.38.1] - 2026-08-24

### Fixed
- verify managed WP Codebox freshness

## [3.38.0] - 2026-08-23

### Added
- attest release package provenance

### Fixed
- route declared standalone PHP tests

## [3.36.1] - 2026-08-23

### Fixed
- normalize bounded PHPUnit output reads

## [3.36.0] - 2026-08-22

### Added
- summarize actionable fixture failures

## [3.35.17] - 2026-08-22

### Changed
- support managed CLI preflight fixture

### Fixed
- enforce managed PHPUnit selection

## [3.35.16] - 2026-08-21

### Fixed
- compose repository ESLint configs

## [3.35.15] - 2026-08-19

### Fixed
- keep cache cleanup non-fatal

## [3.35.14] - 2026-08-19

### Fixed
- order Git URL delimiter correctly

## [3.35.13] - 2026-08-19

### Fixed
- converge WP Codebox cache origin

## [3.35.12] - 2026-08-19

### Fixed
- expose host smoke runtime roots

## [3.35.10] - 2026-08-18

### Fixed
- Fix WP Codebox PHPUnit recipe evidence

## [3.35.9] - 2026-08-17

### Fixed
- inventory canonical PHPUnit suite

## [3.35.8] - 2026-08-16

### Fixed
- preserve explicit smoke test scope

## [3.35.7] - 2026-08-16

### Fixed
- terminate WP Codebox runs on an unclaimed fatal runtime crash

## [3.35.6] - 2026-08-16

### Fixed
- replay assigned test shard manifests

## [3.35.5] - 2026-08-16

### Fixed
- resolve shared agent runtimes from the installed layout

## [3.35.4] - 2026-08-15

### Fixed
- initialize stale wrapper target
- preflight WP Codebox version

## [3.35.3] - 2026-08-15

### Fixed
- avoid executing dependency entrypoints in PHPStan

## [3.35.2] - 2026-08-14

### Changed
- Bound WordPress timeout diagnostics

## [3.35.1] - 2026-08-14

### Fixed
- Fix WordPress inventory stdout contract

## [3.35.0] - 2026-08-14

### Added
- emit a test inventory so the suite can be sharded

## [3.34.50] - 2026-08-14

### Fixed
- publish referenced PHPUnit output

## [3.34.49] - 2026-08-14

### Fixed
- preserve PHPUnit failure output

## [3.34.48] - 2026-08-14

### Fixed
- resolve symlinked sibling helpers

## [3.34.47] - 2026-08-13

### Fixed
- explain stale database secret setup

## [3.34.46] - 2026-08-12

### Fixed
- stop setup dirtying its own tracked source checkout
- expose recipe provider to Homeboy

## [3.34.45] - 2026-08-12

### Fixed
- use daemon-backed maintenance
- make runner readiness authoritative

## [3.34.44] - 2026-08-10

### Fixed
- repair and register the file routing smoke

## [3.34.43] - 2026-08-09

### Fixed
- execute every selected changed-scope test

## [3.34.42] - 2026-08-09

### Fixed
- name the stage that stopped a zero-test WP Codebox run

## [3.34.41] - 2026-08-07

### Fixed
- resolve PHPStan config paths

## [3.34.40] - 2026-08-06

### Changed
- Internal improvements

## [3.34.39] - 2026-08-06

### Fixed
- resolve the WP Codebox CLI through one validated seam
- repair stale managed Codebox paths

## [3.34.38] - 2026-08-06

### Fixed
- make autofixers contract-safe [AI: OpenAI GPT-5.6 Sol via OpenCode]

## [3.34.37] - 2026-08-05

### Fixed
- parse Node package test counts

## [3.34.36] - 2026-08-05

### Fixed
- discover JavaScript tests in nested packages

## [3.34.35] - 2026-08-04

### Fixed
- retain failed PHPUnit artifacts

## [3.34.34] - 2026-08-04

### Fixed
- resolve runtime helpers through one seam, closing #2507

## [3.34.33] - 2026-08-04

### Fixed
- stop the test runner owning Composer preparation

## [3.34.32] - 2026-08-04

### Changed
- register 50 orphaned extension smokes

## [3.34.31] - 2026-08-04

### Fixed
- activate the target plugin and scope changed PHPUnit files

## [3.34.30] - 2026-08-04

### Fixed
- honor the declared JavaScript test runner for changed tests

## [3.34.29] - 2026-08-03

### Changed
- Install and verify WP Codebox native runtime dependencies

## [3.34.28] - 2026-08-03

### Fixed
- ignore generated lint artifacts

## [3.34.27] - 2026-08-03

### Fixed
- stabilize phpstan scoped smoke

## [3.34.26] - 2026-08-03

### Fixed
- resolve runtime helpers from current layout

## [3.34.25] - 2026-08-03

### Fixed
- stabilize WordPress lint fingerprints

## [3.34.24] - 2026-08-03

### Fixed
- honor project PHPUnit bootstraps

## [3.34.23] - 2026-08-01

### Fixed
- resolve canonical Codebox contracts module

## [3.34.22] - 2026-07-31

### Fixed
- project external database test secrets

## [3.34.21] - 2026-07-30

### Fixed
- register dependency classes lacking a Composer autoloader

## [3.34.20] - 2026-07-30

### Fixed
- raise dependency signature pin depth to clear real plugin layouts
- pin validation dependency signatures against test-stub shadowing

## [3.34.19] - 2026-07-29

### Fixed
- correct validation dependency slug resolution and parsing

## [3.34.18] - 2026-07-29

### Fixed
- seed the declared lint.findings sidecar on clean runs

## [3.34.17] - 2026-07-29

### Fixed
- preserve PHPUnit parser failure evidence

## [3.34.16] - 2026-07-28

### Fixed
- build WordPress assets before dependency pruning

## [3.34.15] - 2026-07-28

### Fixed
- accept untyped recovery zips

## [3.34.13] - 2026-07-28

### Fixed
- publish recovery artifacts

## [3.34.11] - 2026-07-28

### Changed
- drop retired manifest keys and dead validate scripts

### Fixed
- resolve installed validation helpers

## [3.34.9] - 2026-07-27

### Fixed
- bind Codebox locks to process instances
- recover stale Codebox publication locks
- harden Codebox artifact publication
- publish Codebox test artifacts

## [3.34.8] - 2026-07-27

### Fixed
- route composed Node tests

## [3.34.7] - 2026-07-27

### Fixed
- preserve authoritative PHPUnit failures
- normalize PHPUnit sidecar status

## [3.34.6] - 2026-07-27

### Fixed
- exclude generated ESLint output

## [3.34.5] - 2026-07-27

### Fixed
- trust resolved PHPUnit dependencies

## [3.34.4] - 2026-07-26

### Fixed
- preserve PHPUnit multisite topology

## [3.34.3] - 2026-07-26

### Fixed
- compose Codebox PHPUnit tests

## [3.34.1] - 2026-07-26

### Fixed
- exclude the installed dependency tree from lint discovery

## [3.34.0] - 2026-07-26

### Added
- declare reconstructable dependency and build trees for cleanup

## [3.33.0] - 2026-07-26

### Added
- select native database services

## [3.32.0] - 2026-07-25

### Added
- configure WP Codebox database providers

## [3.31.10] - 2026-07-24

### Fixed
- restore explicit PHPUnit runtime preparation

## [3.31.9] - 2026-07-24

### Fixed
- preserve structured PHPUnit failure evidence

## [3.31.8] - 2026-07-24

### Fixed
- ignore nested WordPress build bundles

## [3.31.7] - 2026-07-24

### Fixed
- defer PHPUnit dependency loading

## [3.31.6] - 2026-07-23

### Fixed
- activate PHPUnit validation dependencies

## [3.31.5] - 2026-07-23

### Fixed
- execute local WP Codebox cache refresh directly

## [3.31.4] - 2026-07-23

### Fixed
- forward PHPUnit runtime PHP version

## [3.31.3] - 2026-07-23

### Fixed
- forward PHPUnit database contracts

## [3.31.2] - 2026-07-23

### Fixed
- isolate multisite browser scenarios

## [3.31.1] - 2026-07-23

### Fixed
- resolve shared test helpers from install root

## [3.31.0] - 2026-07-23

### Added
- unblock consumer multisite E2E composition

## [3.30.1] - 2026-07-23

### Fixed
- hydrate Codebox fuzz readiness

## [3.30.0] - 2026-07-22

### Added
- configure multisite runtime inputs

### Fixed
- validate multisite theme inputs

## [3.29.1] - 2026-07-22

### Fixed
- skip absent PHPUnit suites (by Chris Huber)

## [3.29.0] - 2026-07-22

### Added
- feat(wp-codebox): declare immutable runtime overlay profiles ([#2346](https://github.com/Extra-Chill/homeboy-extensions/pull/2346)) (by Chris Huber)

## [3.28.2] - 2026-07-21

### Fixed
- preserve WP Codebox source identity

## [3.28.1] - 2026-07-21

### Changed
- emit generic contract evidence

## [3.28.0] - 2026-07-21

### Added
- enforce Woo compatibility evidence

## [3.27.2] - 2026-07-21

### Fixed
- rebuild extension Composer vendor tree

## [3.27.1] - 2026-07-20

### Fixed
- restore extension readiness check

## [3.27.0] - 2026-07-20

### Added
- add reusable multisite E2E rig

## [3.26.10] - 2026-07-20

### Fixed
- boot multisite runtime for network-only plugin PHPUnit

## [3.26.9] - 2026-07-19

### Changed
- Load component during Codebox PHPUnit lifecycle

## [3.26.8] - 2026-07-18

### Changed
- Make WordPress artifact helpers self-contained

## [3.26.7] - 2026-07-18

### Changed
- Restore WP Codebox PHPUnit runner protocol

## [3.26.6] - 2026-07-18

### Changed
- canonicalize codebox plugin inputs
- remove codebox compatibility discovery
- delegate wordpress runners to codebox cli
- canonicalize wordpress codebox contracts

## [3.26.5] - 2026-07-18

### Fixed
- Fix WP Codebox routing smoke isolation

## [3.26.4] - 2026-07-18

### Fixed
- Fix Homeboy runtime helper path

## [3.26.3] - 2026-07-18

### Fixed
- route declared standalone PHP smokes

## [3.26.1] - 2026-07-17

### Changed
- Model WordPress request constants dynamically

## [3.26.0] - 2026-07-17

### Added
- add extension discovery composition metadata

### Changed
- generate agent task provider contract
- share runner sidecar adapter loading

## [3.24.6] - 2026-07-15

### Fixed
- prevent recursive codebox readiness checks

## [3.24.5] - 2026-07-15

### Changed
- Harden WP Codebox PHPUnit diagnostic artifacts

## [3.24.4] - 2026-07-15

### Changed
- Default WP Codebox PHPUnit mounts to readonly

## [3.24.3] - 2026-07-13

### Fixed
- support recursive package artifacts

## [3.24.2] - 2026-07-13

### Fixed
- align Codebox PHPUnit autoload with bootstrap mode

## [3.24.1] - 2026-07-13

### Fixed
- respect component PHPCS toolchains

## [3.24.0] - 2026-07-13

### Added
- add visual parity attribution

## [3.23.44] - 2026-07-13

### Fixed
- resolve PHPStan dependency paths from component

## [3.23.43] - 2026-07-13

### Fixed
- guard lint gate against corrupted phpstan.phar (#2233)
- gate PHPCS on errors, not warnings (#2234)

## [3.23.42] - 2026-07-12

### Fixed
- Fix #2226: retire Homeboy compat surfaces

## [3.23.41] - 2026-07-12

### Fixed
- treat @wordpress/* runtime externals as resolvable in WordPress lint config
- discover wp-codebox via Homeboy component registry

## [3.23.40] - 2026-07-07

### Changed
- Declare source sync excludes in manifests

## [3.23.39] - 2026-07-07

### Changed
- Declare extension tool diagnostics

## [3.23.38] - 2026-07-07

### Changed
- Trim WP Codebox smoke test fixtures

## [3.23.37] - 2026-07-07

### Changed
- Add wordpress deps provider declaration

## [3.23.36] - 2026-07-06

### Changed
- Use release source path for WordPress packages

## [3.23.35] - 2026-07-06

### Fixed
- Fix WordPress release package source cwd

## [3.23.34] - 2026-07-06

### Fixed
- Fix WordPress release package cwd

## [3.23.33] - 2026-07-04

### Changed
- Add WordPress fuzz manifest contract helper

## [3.23.32] - 2026-07-04

### Changed
- Declare core extension seam data

## [3.23.31] - 2026-07-04

### Changed
- Purge WP Codebox Data Machine plumbing

## [3.23.30] - 2026-07-04

### Changed
- Consolidate WP Codebox contract adapter

## [3.23.29] - 2026-07-04

### Changed
- Materialize WordPress vendor dependencies

## [3.23.28] - 2026-07-04

### Changed
- Converge shell runners on shared harness

## [3.23.27] - 2026-07-04

### Changed
- Consolidate runtime helper smoke coverage

## [3.23.26] - 2026-07-04

### Changed
- Fail explicit PHPUnit no-test scopes

## [3.23.25] - 2026-07-04

### Fixed
- Fix WP Codebox runtime freshness resolution

## [3.23.24] - 2026-07-03

### Changed
- Prefer requested WP Codebox source setup

## [3.23.23] - 2026-07-03

### Changed
- remove OpenCode executor re-export shim

## [3.23.22] - 2026-07-03

### Changed
- Add WP Codebox PHPUnit preload setting

## [3.23.21] - 2026-07-03

### Changed
- Add WordPress fuzz campaign orchestrator

## [3.23.20] - 2026-07-03

### Changed
- Prefer managed WP Codebox fuzz contracts

## [3.23.19] - 2026-07-03

### Changed
- Use runtime contract fixtures in direct tests

## [3.23.18] - 2026-07-03

### Changed
- Promote runtime materialization helpers

## [3.23.17] - 2026-07-03

### Changed
- remove WooCommerce fixtures from WordPress extension

## [3.23.16] - 2026-07-03

### Changed
- Set WP Codebox test runner Node heap default

## [3.23.15] - 2026-07-03

### Fixed
- Fix WP Codebox configured PHPUnit file routing

## [3.23.14] - 2026-07-03

### Changed
- thin Codebox runtime profile boundary

## [3.23.13] - 2026-07-02

### Changed
- Remove product defaults from WordPress runtime paths
- Tighten Codebox artifact result boundary

## [3.23.12] - 2026-07-02

### Changed
- Centralize agent task contract imports

## [3.23.11] - 2026-07-02

### Changed
- Classify WP Codebox PHPUnit profile failures

## [3.23.10] - 2026-07-02

### Changed
- Persist WP Codebox PHPUnit failure artifacts

## [3.23.9] - 2026-07-02

### Changed
- Trim runtime agent CI root barrel
- Document core fuzz plan boundary

## [3.23.8] - 2026-07-02

### Changed
- Remove dead runtime compatibility wrappers

## [3.23.7] - 2026-07-01

### Changed
- Support custom WP Codebox PHPUnit profiles

## [3.23.6] - 2026-07-01

### Changed
- Fail configured PHPUnit runs with no tests directory

## [3.23.5] - 2026-07-01

### Fixed
- stage WP Codebox workload PHP files

## [3.23.4] - 2026-07-01

### Fixed
- Fix WP Codebox resolver default precedence

## [3.23.3] - 2026-07-01

### Changed
- Honor installed WP Codebox defaults in fuzz runner

## [3.23.2] - 2026-07-01

### Changed
- Persist WP Codebox setup overrides

## [3.23.1] - 2026-07-01

### Changed
- Declare extension contract producers
- Test secret env plans against Homeboy contract

## [3.22.19] - 2026-07-01

### Changed
- Validate artifact postprocess contract export when available

## [3.22.18] - 2026-07-01

### Changed
- Remove WordPress fanout reconcile script shim

## [3.22.17] - 2026-07-01

### Fixed
- Fix Codebox fuzz nested plugin metadata

## [3.22.16] - 2026-06-30

### Fixed
- Fix Codebox nested plugin file mapping

## [3.22.15] - 2026-06-30

### Changed
- Honor explicit WP Codebox setup overrides

## [3.22.14] - 2026-06-30

### Changed
- Pass Codebox nested plugin source fields

## [3.22.13] - 2026-06-30

### Changed
- Resolve monorepo WordPress plugin file paths

## [3.22.12] - 2026-06-30

### Changed
- Resolve rig-qualified fuzz component paths

## [3.22.11] - 2026-06-30

### Changed
- Load WP Codebox runtime contract directly from core

## [3.22.10] - 2026-06-30

### Changed
- Package WP Codebox runtime contract source

## [3.22.9] - 2026-06-30

### Changed
- Prefer WP Codebox contracts module for runtime manifest

## [3.22.8] - 2026-06-30

### Changed
- Resolve WP Codebox core from selected cache

## [3.22.7] - 2026-06-30

### Changed
- Prefer WP Codebox cache over stale fuzz env

## [3.22.6] - 2026-06-30

### Fixed
- Fix WP Codebox cache runner exec invocation

## [3.22.5] - 2026-06-30

### Changed
- Require WordPress fuzz runtime contract fields

## [3.22.4] - 2026-06-30

### Fixed
- package wordpress agent task contracts

## [3.22.3] - 2026-06-30

### Changed
- reduce boundary smoke theater

## [3.22.2] - 2026-06-30

### Fixed
- emit codebox replay summary metadata

## [3.22.1] - 2026-06-30

### Changed
- Declare WordPress dependency materialization recipes

## [3.21.18] - 2026-06-30

### Changed
- Map Codebox fuzz runtime primitives

## [3.21.17] - 2026-06-29

### Changed
- Map generic WordPress admin form surfaces

## [3.21.16] - 2026-06-29

### Changed
- Map runtime discovery CRUD surfaces to Codebox workloads

## [3.21.15] - 2026-06-29

### Changed
- Map Codebox observations to fuzz hotspots

## [3.21.14] - 2026-06-29

### Changed
- Add generic WordPress scale fuzz dimensions

## [3.21.13] - 2026-06-29

### Changed
- Map WordPress fuzz workloads to Codebox mutation contracts

## [3.21.12] - 2026-06-29

### Changed
- Require explicit Codebox fuzz contracts

## [3.21.11] - 2026-06-29

### Changed
- Use disposable Codebox destructive fuzz contracts

## [3.21.10] - 2026-06-29

### Changed
- Exclude runner .ci materialization from captured workspace patch

## [3.21.9] - 2026-06-29

### Changed
- Use disposable Codebox mutation semantics
- Map WordPress runtime actions through Codebox contracts
- Add explicit WordPress fuzz surface family contracts

## [3.21.8] - 2026-06-29

### Changed
- Accept disposable Codebox fuzz destruction
- Harden Codebox fuzz runtime preflight

## [3.21.7] - 2026-06-29

### Changed
- add release.update_dependency composer custom-package repin

## [3.21.6] - 2026-06-29

### Changed
- Remove legacy contract compatibility

## [3.21.5] - 2026-06-29

### Fixed
- fix(wp-codebox): suppress inner runtime_task for native run-agent-task self-call

## [3.21.4] - 2026-06-28

### Fixed
- clean vendor/ before composer install in WP build

## [3.21.3] - 2026-06-28

### Changed
- Gate destructive WordPress fuzz runs on Codebox artifacts

## [3.21.2] - 2026-06-28

### Fixed
- canonicalize WP Codebox runtime dispatch

## [3.21.1] - 2026-06-28

### Fixed
- require explicit Codebox runtime overlays

## [3.21.0] - 2026-06-28

### Added
- orchestrate chaos fuzz generation
- add aggressive isolated WordPress fuzz planning

### Fixed
- emit executable Codebox fuzz actions
- align aggressive fuzz readiness

## [3.20.1] - 2026-06-28

### Fixed
- honor AbortSignal/timeoutMs in wp-codebox-recipe-helper to kill+reap wedged recipe-run

## [3.20.0] - 2026-06-28

### Added
- declared local-workspace dependency overrides with peer dedup

## [3.19.30] - 2026-06-28

### Changed
- Harden WP Codebox runtime mount contracts

## [3.19.29] - 2026-06-27

### Fixed
- generate agent-task core contract fixture from core's published contract

## [3.19.28] - 2026-06-27

### Changed
- drop dead per-language runtime helper shims

## [3.19.27] - 2026-06-27

### Fixed
- fix(wp-codebox): forward full secret-env-plan aggregation into sandbox

## [3.19.26] - 2026-06-27

### Changed
- Single-source shared shell runner libs to top-level scripts/lib

## [3.19.25] - 2026-06-27

### Fixed
- probe wp-codebox with `commands` instead of unsupported --version

## [3.19.24] - 2026-06-27

### Changed
- Remove agent-task-contract reexport shims

## [3.19.23] - 2026-06-27

### Changed
- Materialize WordPress fuzz required artifacts

## [3.19.22] - 2026-06-27

### Changed
- Write empty WordPress hotspot artifacts

## [3.19.21] - 2026-06-27

### Changed
- Write WordPress fuzz artifact files

## [3.19.20] - 2026-06-27

### Changed
- Trust fuzz readiness preflight

## [3.19.19] - 2026-06-27

### Fixed
- Fix WordPress contract re-export layout

## [3.19.18] - 2026-06-27

### Changed
- Wire WordPress fuzz runtime readiness

## [3.19.17] - 2026-06-27

### Fixed
- detect block themes by templates/index.html, not theme.json

## [3.19.16] - 2026-06-27

### Changed
- Use public Codebox artifact APIs

## [3.19.15] - 2026-06-27

### Changed
- Add WordPress Codebox client boundary

## [3.19.14] - 2026-06-27

### Changed
- Add WordPress fuzz runtime operation contracts

## [3.19.13] - 2026-06-27

### Changed
- Propagate fuzz result envelope artifacts

## [3.19.12] - 2026-06-27

### Changed
- Emit Codebox runtime package artifact declarations

## [3.19.11] - 2026-06-27

### Changed
- Add Codebox runtime package task schema

## [3.19.10] - 2026-06-27

### Changed
- Tighten extension contract boundaries

## [3.19.9] - 2026-06-27

### Fixed
- Fix Codebox runtime package handoff

## [3.19.8] - 2026-06-27

### Changed
- Add rollback-safe REST fuzz contract

## [3.19.7] - 2026-06-27

### Changed
- Bind REST fuzz fixtures into plans

## [3.19.6] - 2026-06-27

### Changed
- Tier WordPress fuzz surface execution

## [3.19.5] - 2026-06-27

### Changed
- Generalize WordPress query request profiling

## [3.19.4] - 2026-06-27

### Changed
- Use runtime-backed WP Codebox fuzz suites

## [3.19.3] - 2026-06-27

### Changed
- Expand WordPress live surface metadata discovery

## [3.19.2] - 2026-06-27

### Changed
- Clarify fuzz runtime artifact normalization

## [3.19.1] - 2026-06-27

### Changed
- Batch fixture workload matrix runs
- Wire runtime agent CI package tests
- Stream WP Codebox recipe output
- Declare WordPress helper env provider
- Preserve WP Codebox runtime artifacts
- Support WP Codebox PHPUnit source roots
- Use controller client runtime task input

### Fixed
- Fix Codebox provider plugin path precedence

## [3.19.0] - 2026-06-26

### Added
- run WP Codebox browser coverage traces

### Changed
- Stop advertising legacy runtime package aliases
- Echo dispatch identity in runtime outputs
- Add canonical fuzz result envelope
- Add WordPress fuzz manifest validator
- Add WP Codebox browser coverage primitive

### Fixed
- fix(wp-codebox): normalize fanout runtime task abilities
- honor runtime component env
- default runtime package from profile
- normalize neutral runtime package ability

## [3.18.1] - 2026-06-26

### Changed
- Resolve WP Codebox identity once
- dedupe support result helpers

### Fixed
- defer codex refresh to provider runtime

## [3.18.0] - 2026-06-26

### Added
- project canonical fanout adapter metadata

### Fixed
- mark unsupported fuzz as non-proof
- centralize runtime artifact contracts
- share runner contract package

## [3.17.8] - 2026-06-26

### Fixed
- pass codebox bench source roots
- pass fuzz artifact roots to codebox
- mount postprocess artifact roots
- stage postprocess helpers
- relativize postprocess helpers
- preserve normalized postprocess steps
- compact fuzz runner stdout
- map artifact postprocess workloads
- allow large codebox fuzz output
- expose campaign artifacts

## [3.17.7] - 2026-06-26

### Fixed
- emit fuzz result envelope artifact
- expand workload template paths

## [3.17.6] - 2026-06-26

### Fixed
- use public plugin activation command

## [3.17.5] - 2026-06-26

### Changed
- Forward WP Codebox settings to fuzz runner

## [3.17.4] - 2026-06-26

### Changed
- Build PHP fuzz workloads as workload-run input

## [3.17.3] - 2026-06-26

### Changed
- Honor WP Codebox binary setting JSON in fuzz runner

## [3.17.2] - 2026-06-26

### Fixed
- Fix fuzz runner WP Codebox binary override

## [3.17.1] - 2026-06-26

### Fixed
- Fix direct fuzz postprocess input lookup
- Fix direct WP Codebox fuzz execution

## [3.17.0] - 2026-06-26

### Added
- bind fuzz proof outputs

## [3.16.0] - 2026-06-25

### Added
- consume Codebox hotspot artifacts

## [3.15.0] - 2026-06-25

### Added
- adapt fuzz plan cases to Codebox workloads

## [3.14.4] - 2026-06-25

### Fixed
- dedupe fixture matrix diagnostics

## [3.14.3] - 2026-06-25

### Changed
- Skip vendored package fixtures in WordPress builds

## [3.14.2] - 2026-06-25

### Changed
- Normalize Codebox executor events

## [3.14.1] - 2026-06-25

### Changed
- Replace static-site matrix with generic fixture workloads

## [3.14.0] - 2026-06-25

### Added
- stabilize WordPress fuzz outputs

## [3.13.36] - 2026-06-25

### Fixed
- Fix WP Codebox source CLI export

## [3.13.35] - 2026-06-25

### Changed
- Normalize bench scenario profiler metrics

## [3.13.34] - 2026-06-25

### Changed
- Preserve normalized fuzz summary metrics

## [3.13.33] - 2026-06-25

### Changed
- Normalize workload profiler artifact metrics

## [3.13.32] - 2026-06-25

### Changed
- Read nested workload execution metrics

## [3.13.31] - 2026-06-25

### Changed
- Read workload execution metrics from Codebox results

## [3.13.30] - 2026-06-25

### Changed
- Synthesize Codebox fuzz result artifacts

## [3.13.29] - 2026-06-25

### Changed
- Embed source PHP workload files

## [3.13.28] - 2026-06-25

### Changed
- Pass runtime requirements to Codebox CLI

## [3.13.27] - 2026-06-25

### Changed
- Pass workload steps to Codebox fuzz runtime

## [3.13.26] - 2026-06-25

### Changed
- Emit runtime args for Codebox fuzz workloads

## [3.13.25] - 2026-06-24

### Changed
- Embed fixture payloads in SSI matrix artifacts
- Collect SSI fixture results from Codebox executions
- Use SSI allow-failure flag for matrix collection
- Keep SSI fixture matrix collecting failed validations
- Mount SSI fixture matrix artifacts in Codebox
- Use supported WP Codebox plugin activation steps

## [3.13.24] - 2026-06-24

### Changed
- Collect SSI fixture results from Codebox executions

## [3.13.23] - 2026-06-24

### Changed
- Use SSI allow-failure flag for matrix collection

## [3.13.22] - 2026-06-24

### Changed
- Keep SSI fixture matrix collecting failed validations

## [3.13.21] - 2026-06-24

### Changed
- Mount SSI fixture matrix artifacts in Codebox

## [3.13.20] - 2026-06-24

### Changed
- Use supported WP Codebox plugin activation steps

## [3.13.19] - 2026-06-24

### Fixed
- Fix SSI fixture matrix activation step schema

## [3.13.18] - 2026-06-24

### Changed
- Translate Codebox fuzz measurements

## [3.13.17] - 2026-06-24

### Fixed
- Fix SSI fixture matrix workflow step schema

## [3.13.16] - 2026-06-24

### Fixed
- Fix SSI fixture matrix extra plugins schema

## [3.13.15] - 2026-06-24

### Changed
- Mount SSI in fixture matrix recipes

## [3.13.14] - 2026-06-24

### Changed
- Expose typed WordPress dependency metadata

## [3.13.13] - 2026-06-24

### Changed
- Collect SSI fixture matrix diagnostics

## [3.13.12] - 2026-06-24

### Changed
- Probe npm global root for WP Codebox CLI

## [3.13.11] - 2026-06-24

### Changed
- Discover global WP Codebox CLI entrypoints

## [3.13.10] - 2026-06-24

### Changed
- Accept existing JS WP Codebox entrypoints
- Accept JS WP Codebox CLI entrypoints
- Skip stale WP Codebox wrappers

## [3.13.9] - 2026-06-24

### Changed
- Discover global WP Codebox recipe builders

## [3.13.8] - 2026-06-24

### Changed
- Run npm fallback after empty WordPress PHPUnit discovery

## [3.13.7] - 2026-06-24

### Changed
- Publish fanout reconciliation contract statuses

## [3.13.6] - 2026-06-24

### Changed
- Stabilize WordPress fuzz preflight

## [3.13.5] - 2026-06-24

### Changed
- Add deterministic loop fanout primitives

## [3.13.4] - 2026-06-24

### Changed
- Quarantine legacy Codebox aliases

## [3.13.3] - 2026-06-24

### Changed
- Tighten Codebox public adapter boundary

## [3.13.2] - 2026-06-24

### Changed
- Remove legacy Codebox result adapters
- Use public Codebox adapter boundaries

## [3.13.1] - 2026-06-24

### Fixed
- Fix public fuzz CLI invocation shape
- Fix public fuzz Codebox binary selection

## [3.13.0] - 2026-06-24

### Added
- add fuzz runtime task adapter

## [3.12.74] - 2026-06-23

### Changed
- Centralize WP Codebox result boundary

## [3.12.73] - 2026-06-23

### Fixed
- Fix WP Codebox public CLI payload dispatch

## [3.12.72] - 2026-06-23

### Changed
- Use public Codebox CLI for WordPress fuzz runs

## [3.12.71] - 2026-06-23

### Changed
- Add WordPress fuzz campaign compiler

## [3.12.70] - 2026-06-23

### Changed
- Decouple generic runtime CI from WP Codebox

## [3.12.69] - 2026-06-23

### Changed
- Align Codebox runtime package substrate
- Lift runtime package provider options
- Align Codebox runtime package tasks

## [3.12.68] - 2026-06-23

### Changed
- Add WordPress fuzz performance evidence

## [3.12.67] - 2026-06-23

### Changed
- Add WordPress CRUD result contract
- Add WordPress live surface discovery
- Add generic REST request case artifacts

## [3.12.66] - 2026-06-23

### Changed
- Merge duplicate Codebox runtime contracts

## [3.12.65] - 2026-06-23

### Fixed
- derive fuzz campaign safety

## [3.12.64] - 2026-06-23

### Changed
- Preserve fuzz inputs across Lab remaps

## [3.12.63] - 2026-06-23

### Changed
- Gate WordPress fuzz on runtime capabilities

## [3.12.62] - 2026-06-23

### Changed
- Validate Codebox runtime ability contract

## [3.12.61] - 2026-06-23

### Changed
- Pass WP Codebox monorepo source paths to fuzz

## [3.12.60] - 2026-06-23

### Changed
- Pass fuzz workload root to WordPress runner

## [3.12.59] - 2026-06-23

### Changed
- Extract fuzz contract builders

## [3.12.58] - 2026-06-22

### Changed
- Accept embedded runtime success results
- Preserve Codebox workspace mount refs
- Keep Codebox runtime substrate internal

## [3.12.57] - 2026-06-22

### Changed
- Prefer explicit fuzz artifact roles

## [3.12.56] - 2026-06-22

### Changed
- Read embedded fuzz result artifacts

## [3.12.55] - 2026-06-22

### Changed
- Mount fuzz workload roots in Codebox

## [3.12.54] - 2026-06-22

### Changed
- Clean PHPUnit cache after WP Codebox tests

## [3.12.53] - 2026-06-22

### Changed
- Forward Codebox chat handler components

## [3.12.52] - 2026-06-22

### Changed
- Forward Agents API runtime requirements to Codebox

## [3.12.51] - 2026-06-22

### Changed
- Honor WordPress release package settings

## [3.12.50] - 2026-06-22

### Changed
- Normalize fuzz error statuses

## [3.12.49] - 2026-06-22

### Changed
- Project generic fuzz primitives into Codebox

## [3.12.48] - 2026-06-22

### Changed
- Project fuzz plan cases into Codebox

## [3.12.47] - 2026-06-22

### Changed
- Remove legacy Data Machine Codebox compat lane

## [3.12.46] - 2026-06-22

### Changed
- Make WordPress agent contracts installable

## [3.12.45] - 2026-06-22

### Changed
- Mount fuzz workload runtime plugins

## [3.12.44] - 2026-06-22

### Changed
- Dedupe WordPress generic agent contracts

## [3.12.43] - 2026-06-22

### Changed
- Project fuzz manifests into Codebox cases

## [3.12.42] - 2026-06-22

### Changed
- Allow WordPress builds to skip nested packages

## [3.12.41] - 2026-06-22

### Changed
- Prefer managed Codebox cache for fuzz runs

## [3.12.40] - 2026-06-22

### Changed
- Preserve fuzz agent task goals

## [3.12.39] - 2026-06-22

### Changed
- Prefer discovered Codebox CLI over stale fuzz settings

## [3.12.38] - 2026-06-22

### Changed
- Prefer cached WP Codebox CLI for fuzz runs

## [3.12.37] - 2026-06-22

### Fixed
- Fix fuzz runner Codebox core setting env

## [3.12.36] - 2026-06-22

### Changed
- Use Codebox contracts entrypoint for fuzz runner

## [3.12.35] - 2026-06-22

### Changed
- Derive Codebox core module for fuzz runner

## [3.12.34] - 2026-06-22

### Changed
- Pass Codebox core module to fuzz runner

## [3.12.33] - 2026-06-22

### Changed
- Resolve fuzz runner Codebox runtime path

## [3.12.32] - 2026-06-22

### Changed
- Pass goal to Codebox fuzz suites

## [3.12.31] - 2026-06-22

### Changed
- Require public Codebox result envelopes

## [3.12.30] - 2026-06-22

### Changed
- Add WP Codebox fuzz suite contract canary
- Remove docs-agent-specific runner fixtures
- Delegate to WP Codebox normalizers
- Extract workspace publication lifecycle
- Centralize agent task outcome normalization
- Prefer public Codebox fuzz workload APIs
- Normalize WordPress fuzz budgets
- Add DB fuzz planning primitives
- Move WooCommerce defaults behind product adapters
- Use semantic full-surface coverage matching
- Centralize WordPress surface vocabulary
- Route fuzz runner through Codebox adapter
- Canonicalize WP Codebox fuzz suite vocabulary
- Use focused WP Codebox entrypoints
- Add generic block fuzz cases
- Plan admin page fuzz interactions
- Expand WordPress CRUD fuzz planning
- Plan REST fuzz cases by method
- Normalize WordPress fuzz surface types

### Fixed
- Fix Codebox typed artifact expectations

## [3.12.28] - 2026-06-22

### Changed
- Extract raw Codebox fuzz results in runner CLI

## [3.12.27] - 2026-06-22

### Changed
- Extract raw Codebox fuzz results

## [3.12.26] - 2026-06-22

### Changed
- Extract deeply nested Codebox fuzz results

## [3.12.25] - 2026-06-22

### Changed
- Extract nested Codebox fuzz results

## [3.12.24] - 2026-06-22

### Changed
- Use canonical WP Codebox fuzz ability

## [3.12.23] - 2026-06-22

### Changed
- Mount WP Codebox for fuzz runtime tasks

## [3.12.22] - 2026-06-22

### Changed
- Stabilize WP Codebox fuzz suite contract

## [3.12.21] - 2026-06-22

### Changed
- Add Codebox fuzz sandbox tool policy

## [3.12.20] - 2026-06-22

### Fixed
- Fix installed WordPress fuzz task contracts

## [3.12.19] - 2026-06-22

### Changed
- Surface WP Codebox fuzz dispatch failures

## [3.12.18] - 2026-06-22

### Changed
- Clean WordPress runtime adapter boundaries

## [3.12.17] - 2026-06-22

### Changed
- Wrap fuzz dispatch as Codebox run-agent-task input

## [3.12.16] - 2026-06-22

### Changed
- Dispatch WordPress fuzz runs through WP Codebox

## [3.12.15] - 2026-06-22

### Changed
- Make Codebox run-agent-task contract the default
- Add worktree PR capability bundles

## [3.12.14] - 2026-06-22

### Changed
- Add manifest runtime invocation contract

## [3.12.13] - 2026-06-22

### Changed
- Add Codebox fuzz runner dispatch

### Fixed
- Fix WordPress fuzz runner installed dependencies

## [3.12.12] - 2026-06-22

### Changed
- Add WordPress workload setup declarations

## [3.12.11] - 2026-06-22

### Fixed
- thin codebox workflow internals

## [3.12.10] - 2026-06-22

### Fixed
- Fix WordPress fuzz runner script execution

## [3.12.9] - 2026-06-22

### Fixed
- remove codebox agents api defaults

## [3.12.8] - 2026-06-22

### Changed
- Add WordPress fuzz manifest contract

## [3.12.7] - 2026-06-22

### Changed
- Add WordPress REST route discovery helper

## [3.12.6] - 2026-06-22

### Changed
- Add runtime execution kind contracts
- Extract generic fanout reconcile primitives

## [3.12.5] - 2026-06-22

### Fixed
- align codebox public contracts

## [3.12.4] - 2026-06-21

### Changed
- Add WordPress performance observation aggregation

## [3.12.3] - 2026-06-21

### Changed
- Add WordPress runtime surface discovery helper

### Fixed
- adapt WordPress fuzz runner to Codebox suites

## [3.12.2] - 2026-06-21

### Fixed
- keep Codebox recipe helper install-local

## [3.12.1] - 2026-06-21

### Fixed
- use public WP Codebox contracts

## [3.12.0] - 2026-06-21

### Added
- account for expected WordPress fuzz surfaces

### Changed
- Add generic WordPress fuzz primitives

## [3.11.1] - 2026-06-21

### Changed
- Add generic WordPress discovery surfaces

### Fixed
- tighten wordpress fuzz artifact contracts
- remove fuzz runner bench fallbacks

## [3.11.0] - 2026-06-21

### Added
- pass WordPress runtime evidence steps

## [3.10.3] - 2026-06-21

### Changed
- Isolate WP Codebox adapter boundary

## [3.10.2] - 2026-06-21

### Fixed
- make runtime full run runtime-agnostic

## [3.10.1] - 2026-06-21

### Fixed
- report bench artifacts from shared-state mount

## [3.10.0] - 2026-06-21

### Added
- expand generic WordPress fuzz coverage artifacts

## [3.9.8] - 2026-06-21

### Fixed
- keep bench artifact refs minimal

## [3.9.7] - 2026-06-21

### Changed
- Centralize WP Codebox run task contract schemas

## [3.9.6] - 2026-06-21

### Fixed
- emit portable bench artifact refs

## [3.9.5] - 2026-06-21

### Fixed
- keep wordpress recipe helper packaged

## [3.9.4] - 2026-06-21

### Fixed
- emit valid bench artifact refs

## [3.9.3] - 2026-06-21

### Changed
- Centralize WP Codebox adapter compatibility

## [3.9.2] - 2026-06-21

### Changed
- Split deterministic loop runner from agent task execution

## [3.9.1] - 2026-06-21

### Fixed
- preserve prepared dependency plugin slugs

## [3.9.0] - 2026-06-21

### Added
- convert WordPress surfaces into fuzz plans

## [3.8.4] - 2026-06-21

### Changed
- Select runtime executors explicitly

## [3.8.3] - 2026-06-21

### Changed
- Extract generic fanout reconcile runtime surface

## [3.8.2] - 2026-06-21

### Changed
- centralize Codebox artifact discovery

## [3.8.1] - 2026-06-21

### Changed
- Resolve object dependencies before preflight

## [3.8.0] - 2026-06-21

### Added
- normalize WordPress fuzz result artifacts
- add WordPress fuzz runner bridge

### Changed
- Fail invalid Codebox typed artifacts
- Support packaged WordPress dependency subdirs
- Extract generic agent loop runner
- Centralize agent task planning primitives
- Add WP Codebox fuzz plan recipe adapter
- Add WordPress hook surface discovery
- Add WP Codebox command diagnostics planning
- Add WordPress fuzz schema contracts
- Add WP Codebox fuzz-run consumer
- Add WordPress frontend URL surface discovery
- Add WordPress AJAX action surface planning
- Add Codebox role matrix recipe inputs
- Add WordPress discovery inventory helper
- Add WordPress admin fuzz surface discovery
- Use Codebox plugin-state for fixture activation
- Map WordPress fixture profiles to site seeds
- Add WP Codebox checkpoint isolation to bench recipes
- Add WordPress REST fuzz surface discovery adapter
- Add WordPress fuzz coverage aggregation

## [3.7.62] - 2026-06-21

### Changed
- Tighten Codebox runtime adapter boundary

## [3.7.61] - 2026-06-21

### Changed
- Align Codebox adapter with public runtime contracts
- Add Codebox provider adapter boundary

## [3.7.60] - 2026-06-21

### Changed
- Add Codebox provider adapter boundary

## [3.7.59] - 2026-06-21

### Changed
- Isolate Data Machine bundle result mapping

## [3.7.58] - 2026-06-21

### Changed
- Honor WP Codebox binary bench setting

## [3.7.57] - 2026-06-21

### Changed
- Normalize WP Codebox runtime outcomes

## [3.7.56] - 2026-06-21

### Changed
- Read WP Codebox binary from settings JSON

## [3.7.55] - 2026-06-21

### Changed
- Accept WP Codebox binary setting

## [3.7.54] - 2026-06-20

### Changed
- Add WordPress fuzz coverage primitives

## [3.7.53] - 2026-06-20

### Changed
- Emit REST DB query shapes

## [3.7.52] - 2026-06-20

### Changed
- Attach WP Codebox failure diagnostics artifacts
- Guard WP Codebox external HTTP bench primitive
- Preserve WP Codebox failed bench results
- Load WP Codebox workload JSON fixtures

## [3.7.51] - 2026-06-19

### Changed
- Add WordPress full-surface coverage reports

## [3.7.50] - 2026-06-19

### Changed
- Consume current WP Codebox envelopes

## [3.7.49] - 2026-06-19

### Changed
- Normalize browser request coverage evidence

## [3.7.48] - 2026-06-19

### Changed
- Add WordPress DB inventory artifacts

## [3.7.47] - 2026-06-19

### Changed
- Prefer Codebox artifact result envelopes

## [3.7.46] - 2026-06-19

### Changed
- Correlate REST DB query profiles

## [3.7.45] - 2026-06-19

### Changed
- Profile REST route DB queries

## [3.7.44] - 2026-06-19

### Changed
- Resolve REST route matrix budgets

## [3.7.43] - 2026-06-19

### Changed
- Preserve Codebox typed artifact handoffs

## [3.7.42] - 2026-06-19

### Changed
- Report REST route matrix artifacts

## [3.7.41] - 2026-06-19

### Changed
- Add WordPress external HTTP guardrails

## [3.7.40] - 2026-06-19

### Changed
- Generate REST request cases from route schemas

## [3.7.39] - 2026-06-19

### Changed
- Add WordPress REST route matrix helper

## [3.7.38] - 2026-06-19

### Changed
- Thin Codebox artifact adapter boundary

## [3.7.37] - 2026-06-19

### Changed
- Resolve Codebox helpers from installed runtime

## [3.7.36] - 2026-06-19

### Changed
- Restore generic runtime CI inputs

## [3.7.35] - 2026-06-19

### Changed
- Normalize runtime agent task contracts

## [3.7.34] - 2026-06-19

### Changed
- Mount bundled Agents API for Codebox runtimes

## [3.7.33] - 2026-06-19

### Changed
- Use shared Codebox core loader

## [3.7.32] - 2026-06-19

### Changed
- Clean up agent runtime package surface

## [3.7.31] - 2026-06-19

### Fixed
- Fix Codebox runtime requirements and workspace contract

## [3.7.30] - 2026-06-19

### Changed
- Centralize Codebox runtime profile compatibility

## [3.7.29] - 2026-06-19

### Changed
- Consume canonical WordPress runtime settings

## [3.7.28] - 2026-06-19

### Changed
- Extract generic replay envelope primitives
- Extract deterministic workspace lifecycle
- Add explicit runtime execution descriptors

## [3.7.27] - 2026-06-19

### Changed
- Add generic finding packet fanout helpers

## [3.7.26] - 2026-06-19

### Changed
- Thin Codebox runtime adapter boundary

## [3.7.25] - 2026-06-19

### Changed
- Remove Data Machine-specific runtime coupling
- Decouple agent runtime selection from Codebox

## [3.7.24] - 2026-06-19

### Changed
- Add standalone agent runtime integrations

## [3.7.23] - 2026-06-19

### Changed
- Implement OpenCode agent task executor

## [3.7.22] - 2026-06-19

### Changed
- Add generic seams for WordPress runtime backends

## [3.7.21] - 2026-06-19

### Changed
- Extract audit fanout runtime provider seam

## [3.7.20] - 2026-06-19

### Changed
- Quarantine remaining Codebox runtime surfaces

## [3.7.19] - 2026-06-19

### Changed
- Decouple WordPress agent runtime selection

## [3.7.18] - 2026-06-19

### Changed
- Register OpenCode agent runtime

## [3.7.17] - 2026-06-18

### Changed
- Decouple agent runtime selection from Codebox

## [3.7.16] - 2026-06-18

### Changed
- Add generic fanout reconcile workflow

## [3.7.15] - 2026-06-18

### Changed
- Remove Data Machine agent CI workflow wrapper

## [3.7.14] - 2026-06-18

### Changed
- Project Codebox transcripts as typed artifacts

### Fixed
- never fail the wordpress lint gate on a missing sidecar writer

## [3.7.13] - 2026-06-18

### Changed
- Add generic runtime agent full-run workflow

## [3.7.12] - 2026-06-18

### Changed
- Generalize runtime profile defaults

## [3.7.11] - 2026-06-18

### Changed
- Centralize Codebox runtime profiles

## [3.7.10] - 2026-06-18

### Changed
- Add generic runtime output projections

## [3.7.9] - 2026-06-18

### Changed
- Add runtime execution descriptors to agent CI

## [3.7.8] - 2026-06-18

### Changed
- Forward Codebox runtime profiles

## [3.7.7] - 2026-06-18

### Changed
- Add generic Codebox runtime invocation config

## [3.7.6] - 2026-06-18

### Fixed
- aggregate host-smoke failures instead of failing one per run (#4682)

## [3.7.5] - 2026-06-18

### Fixed
- neutralize runtime version setting

## [3.7.4] - 2026-06-18

### Fixed
- repair DB-activation PHPUnit smoke canary on main

## [3.7.3] - 2026-06-18

### Changed
- Enforce generic runtime boundaries

## [3.7.2] - 2026-06-18

### Changed
- Genericize adapter fixture examples

## [3.7.1] - 2026-06-18

### Changed
- Add runtime provider resolver groundwork

### Fixed
- Fix fanout reconcile runner task determinism

## [3.7.0] - 2026-06-18

### Added
- add static-site fanout adapter

## [3.6.1] - 2026-06-18

### Changed
- Add WP Codebox runtime tool bridge

### Fixed
- Fix WP Codebox runtime bridge mu-plugin loading

## [3.6.0] - 2026-06-18

### Added
- add generic fanout reconcile runner

## [3.5.0] - 2026-06-18

### Added
- support runtime component profiles

## [3.4.10] - 2026-06-18

### Changed
- Add WP Codebox provider preflight manifests

## [3.4.9] - 2026-06-18

### Fixed
- fix(wp-codebox): normalize agent task outcomes

## [3.4.8] - 2026-06-18

### Fixed
- fix(wp-codebox): preserve provider failure outcomes

## [3.4.7] - 2026-06-17

### Fixed
- support monorepo source roots in Codebox benches

## [3.4.5] - 2026-06-17

### Fixed
- fix(wp-codebox): pass host tool policy to Data Machine
- fix(wp-codebox): keep valid Codex access tokens

## [3.4.4] - 2026-06-17

### Changed
- Surface benchmark artifact viewer URLs

## [3.4.3] - 2026-06-17

### Fixed
- fix(wp-codebox): persist refreshed Codex auth

## [3.4.2] - 2026-06-17

### Fixed
- fix(wp-codebox): project Homeboy tool policy
- Fix PHPStan partial config ruleset handling

## [3.4.1] - 2026-06-17

### Changed
- Add WordPress runtime task planner

## [3.4.0] - 2026-06-17

### Added
- feat(wp-codebox): declare executable readiness

## [3.3.12] - 2026-06-17

### Changed
- Verify agent-task contract drift against Homeboy core

## [3.3.11] - 2026-06-17

### Fixed
- fix(wp-codebox): consume homeboy secret env plans

## [3.3.10] - 2026-06-17

### Changed
- Add Data Machine runtime profile for Codebox
- Add WP Codebox artifact manifest resolver

## [3.3.9] - 2026-06-17

### Changed
- split datamachine agent ci helpers

## [3.3.8] - 2026-06-17

### Fixed
- preflight stale codex codebox auth

## [3.3.7] - 2026-06-17

### Changed
- Stabilize WP Codebox artifact helper

## [3.3.6] - 2026-06-17

### Fixed
- remap lab runtime component contracts

## [3.3.5] - 2026-06-17

### Changed
- Extract provider outcome normalizer
- Centralize agent task runner contract

## [3.3.4] - 2026-06-17

### Fixed
- remap lab validation runtime paths

## [3.3.3] - 2026-06-17

### Changed
- Add WordPress bench JSON artifact helper

## [3.3.2] - 2026-06-17

### Changed
- Add WP Codebox artifact lookup helper
- Add generic agent task runner spec

## [3.3.1] - 2026-06-17

### Changed
- Add static visual parity helper

## [3.3.0] - 2026-06-17

### Added
- expose datamachine agent ci plan helper

## [3.2.11] - 2026-06-17

### Changed
- Split Codebox runtime from Data Machine CI policy

## [3.2.10] - 2026-06-17

### Changed
- use runner exec for remote scripts

## [3.2.9] - 2026-06-17

### Fixed
- fix(wp-codebox): consume canonical artifact declarations

## [3.2.8] - 2026-06-17

### Changed
- Add WordPress workload profile helper

### Fixed
- fix(wp-codebox): use OpenCode auth for Claude Code

## [3.2.7] - 2026-06-17

### Changed
- Add WP Codebox recipe helper

### Fixed
- fix(wp-codebox): declare Codex credential sources

## [3.2.6] - 2026-06-17

### Fixed
- preserve codebox typed bundle outputs

## [3.2.5] - 2026-06-17

### Fixed
- remove shared core helper fallbacks

## [3.2.4] - 2026-06-17

### Changed
- share wp-codebox recipe execution helper

## [3.2.3] - 2026-06-17

### Fixed
- preflight defaulted codex provider plugins

## [3.2.2] - 2026-06-17

### Fixed
- prefer runtime helpers in extension wrappers
- declare wp-codebox runtime policy defaults
- drop stale WordPress audit role exceptions

## [3.2.0] - 2026-06-17

### Added
- publish WordPress page profiling helpers

## [3.1.0] - 2026-06-17

### Added
- make AI runtimes first-class

### Fixed
- consolidate wp-codebox agent runtime
- allow non-codebox manifest runtimes

## [2.124.0] - 2026-06-16

### Added
- make AI runtimes first-class

## [2.123.0] - 2026-06-16

### Added
- add experimental OpenCode agent runtime contract

### Changed
- move wp-codebox runtime adapter
- Stage WP Codebox as an agent runtime package

### Fixed
- mount provider plugin paths for Codebox tasks
- declare WordPress agent backend policy
- package Codebox executor with WordPress extension
- fail Codebox tasks on embedded runtime failure
- surface provider secret env requirements
- avoid default Codebox sandbox agent
- preserve embedded runtime failures
- expose Codebox provider secret defaults
- honor codex provider plugin config
- map repo loop workspace for Codebox
- ignore global provider plugin paths for codex
- keep WordPress Codebox provider relink-safe
- map repo-loop artifacts to Codebox declarations

## [2.122.2] - 2026-06-16

### Fixed
- propagate failed agent runtime outcomes
- align Codebox agent task provider contract

## [2.122.1] - 2026-06-16

### Fixed
- forward repo-loop inputs to runtime tasks

## [2.122.0] - 2026-06-16

### Added
- support Codebox typed artifact declarations

## [2.121.58] - 2026-06-16

### Fixed
- keep bench env out of phpunit recipes

## [2.121.57] - 2026-06-16

### Fixed
- stop auto-running PHP smoke scripts

## [2.121.56] - 2026-06-16

### Fixed
- make sidecar writer available to standalone lint runs

## [2.121.55] - 2026-06-16

### Fixed
- validate wordpress runtime overlays

## [2.121.54] - 2026-06-16

### Fixed
- forward ability tools to codebox tasks

## [2.121.53] - 2026-06-16

### Fixed
- keep codex provider stack explicit

## [2.121.52] - 2026-06-15

### Fixed
- prepare nested runtime components

## [2.121.51] - 2026-06-15

### Fixed
- advertise wordpress manifest capabilities

## [2.121.50] - 2026-06-15

### Fixed
- advertise wordpress loop capabilities

## [2.121.49] - 2026-06-15

### Fixed
- hide codebox behind wordpress agent executor

## [2.121.48] - 2026-06-15

### Fixed
- preserve parent codebox component contracts

## [2.121.47] - 2026-06-15

### Changed
- remove brittle Codebox profile smoke

## [2.121.46] - 2026-06-15

### Fixed
- refresh wp codebox composer autoload

## [2.121.45] - 2026-06-15

### Fixed
- pass component contracts through codebox executor

## [2.121.44] - 2026-06-15

### Changed
- cover wp codebox extra plugin autoload prep

## [2.121.43] - 2026-06-15

### Fixed
- prepare wp codebox trace dependencies

## [2.121.42] - 2026-06-15

### Fixed
- use production composer autoload for wp codebox

## [2.121.41] - 2026-06-15

### Fixed
- add wp codebox validation profile

## [2.121.40] - 2026-06-15

### Fixed
- expose targeted WordPress host smoke reruns

## [2.121.39] - 2026-06-15

### Fixed
- harden WordPress host smoke diagnostics

## [2.121.38] - 2026-06-15

### Fixed
- pass component contracts to Codebox

## [2.121.37] - 2026-06-15

### Fixed
- prepare composer autoload for wp codebox tests

## [2.121.36] - 2026-06-15

### Fixed
- declare Codebox agent task role aliases
- declare WordPress test result parser adapter

## [2.121.35] - 2026-06-15

### Fixed
- declare WordPress trace toolchain provenance

## [2.121.34] - 2026-06-15

### Fixed
- declare WordPress release token preflight

## [2.121.33] - 2026-06-15

### Fixed
- preflight Codex provider plugin paths

## [2.121.32] - 2026-06-14

### Fixed
- default validation dependencies to array

## [2.121.31] - 2026-06-14

### Fixed
- detect php ai client overlay from lab cwd

## [2.121.30] - 2026-06-14

### Fixed
- detect custom provider auth php ai client overlay

## [2.121.29] - 2026-06-14

### Fixed
- use codebox php ai client overlay contract
- default php ai client overlay for codebox tasks

## [2.121.28] - 2026-06-14

### Fixed
- keep WordPress bench dependency provenance parseable

## [2.121.27] - 2026-06-14

### Fixed
- publish WordPress bench review summaries

## [2.121.26] - 2026-06-14

### Fixed
- preserve WP Codebox bench recipe fixture inputs

## [2.121.25] - 2026-06-14

### Fixed
- default provider for runtime bundle tasks

## [2.121.24] - 2026-06-14

### Fixed
- forward Codebox structured task fields

## [2.121.23] - 2026-06-14

### Fixed
- prepare codebox runtime component plugins

## [2.121.22] - 2026-06-13

### Fixed
- prioritize codebox runner command tool

## [2.121.21] - 2026-06-13

### Fixed
- expose codebox runner command tool

## [2.121.20] - 2026-06-13

### Fixed
- Fix WP Codebox cache updater npm path

## [2.121.19] - 2026-06-13

### Fixed
- preserve codebox runtime config in runner

## [2.121.18] - 2026-06-13

### Fixed
- catalog WordPress bench gateway dependencies

## [2.121.17] - 2026-06-13

### Fixed
- forward generic Codebox runtime config

## [2.121.16] - 2026-06-13

### Changed
- Add WP Codebox visual compare helper

## [2.121.15] - 2026-06-13

### Fixed
- scope WordPress bench dependencies by profile

## [2.121.14] - 2026-06-13

### Fixed
- align bench dependency composer preparation

## [2.121.13] - 2026-06-13

### Fixed
- default codex codebox stack to generic primitives
- keep codebox runtime stack generic
- expand codex codebox defaults

## [2.121.12] - 2026-06-13

### Fixed
- keep codebox runtime stack generic
- expand codex codebox defaults

## [2.121.11] - 2026-06-13

### Fixed
- prefer stable WP Codebox recipe builder imports
- unify WP Codebox recipe builder loading

## [2.121.10] - 2026-06-13

### Fixed
- centralize WP Codebox command resolution
- normalize WP Codebox runtime component vocabulary

## [2.121.9] - 2026-06-13

### Fixed
- route Data Machine agent CI through Codebox tasks

## [2.121.8] - 2026-06-13

### Fixed
- normalize runner publication status

## [2.121.7] - 2026-06-13

### Fixed
- use npm install for gitignored lockfiles instead of npm ci
- report WordPress bench dependency build failures

## [2.121.6] - 2026-06-13

### Fixed
- materialize WordPress bench dependency packages
- enforce full workspace contract checks

## [2.121.5] - 2026-06-13

### Fixed
- enforce workspace contract checks

## [2.121.4] - 2026-06-13

### Fixed
- discover WP Codebox runtime core setup

## [2.121.3] - 2026-06-12

### Fixed
- honor configured Codebox binary

## [2.121.2] - 2026-06-12

### Fixed
- preserve tracked file paths in host lifecycle

## [2.121.1] - 2026-06-12

### Fixed
- publish only agent-authored runner files

## [2.121.0] - 2026-06-12

### Added
- add benchmark slow-path matrix reports

## [2.120.7] - 2026-06-12

### Changed
- add bench artifact viewer contract helper

## [2.120.6] - 2026-06-12

### Changed
- ignore runner artifacts in writable path checks

## [2.120.5] - 2026-06-12

### Changed
- enforce host runner writable paths

## [2.120.4] - 2026-06-12

### Fixed
- fix host runner success projection

## [2.120.3] - 2026-06-12

### Fixed
- fix host runner drift checks

## [2.120.2] - 2026-06-12

### Fixed
- fix closed runner pr replacement

## [2.120.1] - 2026-06-12

### Fixed
- fix datamachine agent publication hygiene

## [2.120.0] - 2026-06-12

### Added
- assert release ZIP internal version matches the release before upload

## [2.119.29] - 2026-06-12

### Fixed
- fix datamachine agent stable branch publication

## [2.119.28] - 2026-06-12

### Fixed
- fix datamachine agent host publication base

## [2.119.27] - 2026-06-12

### Changed
- Run host pnpm checks through corepack

## [2.119.26] - 2026-06-12

### Fixed
- fix datamachine agent host lifecycle

## [2.119.25] - 2026-06-12

### Fixed
- fix codebox empty stdout failure evidence

## [2.119.24] - 2026-06-12

### Changed
- Pass runner command PATH env

## [2.119.23] - 2026-06-12

### Changed
- Expose runner command failure details

## [2.119.22] - 2026-06-12

### Changed
- Isolate Codebox agent smoke environment

## [2.119.21] - 2026-06-12

### Changed
- Run pnpm verification through corepack

## [2.119.20] - 2026-06-12

### Changed
- preserve bench artifact viewer metadata

### Fixed
- fix codebox agent-task failure diagnostics

## [2.119.19] - 2026-06-12

### Changed
- Expose terminal engine data in agent results

## [2.119.18] - 2026-06-12

### Changed
- Preserve WP Codebox mount metadata

## [2.119.17] - 2026-06-12

### Fixed
- honor bench overrides in list discovery

## [2.119.16] - 2026-06-12

### Fixed
- filter wp-codebox selected bench discovery

## [2.119.15] - 2026-06-12

### Fixed
- Fix runner workspace capture boundaries

## [2.119.14] - 2026-06-11

### Fixed
- mark rig bench workloads as explicit overrides

## [2.119.13] - 2026-06-11

### Changed
- Use WP Codebox runner workspace preparation

## [2.119.12] - 2026-06-11

### Fixed
- pass rig bench workloads to WP Codebox

## [2.119.11] - 2026-06-11

### Changed
- Seed local runner workspaces for agent CI

## [2.119.10] - 2026-06-11

### Fixed
- run selected WP bench rig overlays

## [2.119.9] - 2026-06-11

### Fixed
- reject duplicate selected WP bench rig scenarios

## [2.119.8] - 2026-06-11

### Fixed
- accept zero exit runner workspace commands

## [2.119.7] - 2026-06-11

### Fixed
- filter wordpress bench rig workloads

## [2.119.6] - 2026-06-11

### Fixed
- load wp codebox plugin in agent runtime

## [2.119.5] - 2026-06-11

### Fixed
- run verification through wp codebox workspace

## [2.119.4] - 2026-06-11

### Changed
- declare codebox cwd materialization

### Fixed
- filter WP Codebox bench scenarios

## [2.119.3] - 2026-06-11

### Fixed
- route runner publication through wp codebox boundary

## [2.119.2] - 2026-06-11

### Fixed
- remove datamachine agent fallback PR path

## [2.119.1] - 2026-06-11

### Fixed
- parse prefixed WP Codebox workload output

## [2.119.0] - 2026-06-11

### Added
- add WooCommerce bench fixture profiles

## [2.118.1] - 2026-06-11

### Fixed
- reject unpublished Data Machine agent writes

## [2.118.0] - 2026-06-11

### Added
- summarize webperf evidence artifacts

## [2.117.9] - 2026-06-11

### Fixed
- preserve Codebox failure evidence

## [2.117.8] - 2026-06-11

### Fixed
- fail fast when Codebox repo workspace is missing

## [2.117.7] - 2026-06-11

### Fixed
- preflight Claude Code Codebox auth

## [2.117.6] - 2026-06-11

### Fixed
- preflight Codebox agent task model config

## [2.117.5] - 2026-06-11

### Fixed
- persist Codebox transcript artifacts

## [2.117.4] - 2026-06-11

### Fixed
- upload Codebox transcript artifacts

## [2.117.3] - 2026-06-10

### Fixed
- accept successful Codebox agent fallback

## [2.117.2] - 2026-06-10

### Fixed
- preserve Codebox failure evidence refs

## [2.117.1] - 2026-06-10

### Fixed
- add generic WP Codebox ability bridge

## [2.117.0] - 2026-06-10

### Added
- add context repository inputs to agent CI

### Fixed
- expose typed Codebox bundle outputs

## [2.116.5] - 2026-06-09

### Fixed
- include runtime metadata in Codebox tool policy

## [2.116.4] - 2026-06-09

### Fixed
- prepare WooCommerce PHPUnit runs

## [2.116.3] - 2026-06-09

### Fixed
- pass agent-task secret env to Codebox

## [2.116.2] - 2026-06-09

### Fixed
- explain missing WP Codebox core module

## [2.116.1] - 2026-06-09

### Fixed
- improve host smoke diagnostics

## [2.116.0] - 2026-06-08

### Added
- add WordPress bench query profiler

### Changed
- Route WordPress tests by file type; drop test_backend toggle
- Add post-agent verify gate and real-WordPress smoke backend
- Document Codebox Codex profile boundary
- Configure WP Codebox core module during setup
- Use Codebox Codex overlay profile
- Add WordPress route latency summaries
- Use Codebox recipe run summaries
- Promote WordPress fidelity comparison helpers
- Add WordPress materialized site quality helper
- Add WordPress admin scale sweep normalization
- Preserve Codebox runtime task inputs
- Tidy block quality option formatting
- Add target block quality metrics
- Defer WP Codebox WordPress defaults
- Restore latest WP Codebox bench runtime
- Use stable WP Codebox bench runtime
- Adopt WP Codebox artifact primitives
- Adopt Codebox agent task result normalizer
- Add WordPress helper consumer summaries
- Remove bundled Codebox recipe fallback
- Keep bench artifacts out of tmpfs by default
- Keep WP Codebox bench scratch files with artifacts
- Share runtime helper fallbacks

### Fixed
- pass WP Codebox core module setting to tests
- preserve wp codebox json failure evidence
- support wp codebox core module for phpunit
- preserve wp codebox validation evidence
- support bench extra plugin settings
- pass bench extra plugins to WP Codebox
- configure WP Codebox core bench module
- infer agent task runtime components
- emit component_contracts for WP Codebox 0.8.0 runtime components
- mount agent task runtime plugins
- count PR execution summaries
- count successful PR creation tools
- count recorded PR tool URLs
- load agent runtime components as mu-plugins
- parse WP Codebox agent artifact transcripts
- expose writable workspace tools for read-write Codebox agent tasks
- keep WP Codebox secretEnv recipe key
- use WP Codebox recipe input keys
- use DMC workspace abilities in agent runner
- re-derive WP Codebox core module from disk on cold-cache CI runs
- Fix WP Codebox bench dependency plugin paths
- Fix WP Codebox CLI release fallback
- wire Codebox fanout to Codex subscription
- require explicit Codebox model default
- enable Codebox workspace inspection tools by default
- default Codebox agent task model
- default Codebox provider from plugin path
- avoid default seedless Codebox workspaces
- resolve bundled Agents API path
- default codebox repo cooking runtime
- add WordPress page matrix profiler primitive
- Fix WP Codebox bench default runtime

## [2.115.46] - 2026-06-06

### Changed
- Add WordPress fixture plugin helper

## [2.115.45] - 2026-06-05

### Changed
- Add WordPress bench state sampling helpers

## [2.115.44] - 2026-06-05

### Changed
- Add WordPress bench crawl helper

## [2.115.43] - 2026-06-05

### Changed
- Standardize WordPress bench step-series artifacts

## [2.115.42] - 2026-06-05

### Changed
- Support external Codebox recipe evidence

## [2.115.41] - 2026-06-05

### Fixed
- resolve canonical bundle outputs

## [2.115.40] - 2026-06-05

### Changed
- Honor raw agent bundle failures

## [2.115.39] - 2026-06-05

### Changed
- Honor agent bundle output failures

## [2.115.38] - 2026-06-05

### Changed
- Honor nested agent bundle failures

## [2.115.37] - 2026-06-05

### Fixed
- fix wp-codebox phpunit project bootstrap mode

## [2.115.36] - 2026-06-05

### Fixed
- fix wp-codebox phpunit runner plumbing

## [2.115.35] - 2026-06-05

### Fixed
- fix agent bundle wrapper status normalization
- Fix WordPress release GitHub host proxy

## [2.115.34] - 2026-06-05

### Fixed
- fix agent bundle runner status normalization

## [2.115.33] - 2026-06-05

### Fixed
- fix agent bundle outcome normalization

## [2.115.32] - 2026-06-05

### Fixed
- fix agent bundle runner success normalization

## [2.115.31] - 2026-06-05

### Fixed
- fix agent bundle tool recorder outputs

## [2.115.30] - 2026-06-04

### Fixed
- forward runtime component paths to codebox

## [2.115.29] - 2026-06-04

### Fixed
- avoid importing directory-backed agent bundles

## [2.115.28] - 2026-06-04

### Fixed
- keep generic codebox tasks out of bundle mode

## [2.115.27] - 2026-06-04

### Changed
- Add deterministic WooCommerce shipping bench helper

## [2.115.26] - 2026-06-04

### Changed
- Run agent bundles through Codebox runtime tasks

## [2.115.25] - 2026-06-04

### Fixed
- guard wp-codebox test runner against mis-resolved component paths

## [2.115.24] - 2026-06-04

### Fixed
- normalize agent task semantic outputs

## [2.115.23] - 2026-06-04

### Fixed
- keep WordPress bench prepare opt-in explicit

## [2.115.22] - 2026-06-04

### Fixed
- stabilize WordPress PHPStan release preflight

## [2.115.21] - 2026-06-04

### Changed
- generalize Codebox agent bundle boundary

## [2.115.20] - 2026-06-04

### Fixed
- support WordPress bench prepare steps

## [2.115.19] - 2026-06-04

### Fixed
- preserve WordPress PHPStan overrides in generated configs

## [2.115.18] - 2026-06-04

### Fixed
- scan WordPress PHPStan override symbols
- define ABSPATH for WordPress PHPStan analysis

## [2.115.17] - 2026-06-04

### Fixed
- define ABSPATH for WordPress PHPStan analysis

## [2.115.16] - 2026-06-04

### Fixed
- preflight WordPress dependency plugin packages
- consume canonical Data Machine bundle results

## [2.115.15] - 2026-06-04

### Changed
- add browser trace waterfall attribution

## [2.115.14] - 2026-06-04

### Fixed
- fix Data Machine bundle run normalization

## [2.115.13] - 2026-06-04

### Fixed
- mount Data Machine bundles in Codebox tasks

## [2.115.12] - 2026-06-04

### Fixed
- map Codebox completed status for Homeboy

## [2.115.11] - 2026-06-04

### Fixed
- provide WP Codebox sandbox tool policy

## [2.115.10] - 2026-06-04

### Fixed
- wait for Data Machine bundle jobs to finish

## [2.115.9] - 2026-06-04

### Fixed
- surface host smoke failures in test summaries

## [2.115.8] - 2026-06-04

### Fixed
- use WP Codebox agent task contract

## [2.115.7] - 2026-06-04

### Fixed
- read datamachine bundle stdout results

## [2.115.6] - 2026-06-04

### Fixed
- add bench bootstrap setup seam

## [2.115.5] - 2026-06-04

### Fixed
- cache prepared Composer bench dependencies

## [2.115.4] - 2026-06-04

### Fixed
- use host path for datamachine code file

## [2.115.3] - 2026-06-04

### Fixed
- prepare Composer bench dependencies

## [2.115.2] - 2026-06-04

### Fixed
- pass datamachine bundle config into Codebox

## [2.115.1] - 2026-06-04

### Fixed
- load mounted datamachine workload
- use host workload wrapper path
- prepare composer-backed Codebox plugins

## [2.115.0] - 2026-06-03

### Added
- add Data Machine bundle agent tasks

## [2.114.7] - 2026-06-03

### Fixed
- preserve codebox agent task evidence

## [2.114.6] - 2026-06-03

### Fixed
- preserve codebox config artifacts on timeout

## [2.114.5] - 2026-06-03

### Fixed
- stabilize wordpress build syntax checks

## [2.114.3] - 2026-06-03

### Fixed
- preserve codebox task workspace refs

## [2.114.2] - 2026-06-02

### Fixed
- update wordpress eslint dependencies

## [2.114.1] - 2026-06-02

### Fixed
- run codebox agent tasks in sandbox mode

## [2.114.0] - 2026-06-02

### Added
- include declared WordPress package artifacts

## [2.113.18] - 2026-06-02

### Fixed
- run codebox agent tasks headlessly

## [2.113.17] - 2026-06-02

### Fixed
- update WP Codebox repository references
- pass configured wp cli to codebox agent tasks

## [2.113.16] - 2026-06-02

### Fixed
- bundle wp-codebox recipe builders for wordpress

## [2.113.15] - 2026-06-02

### Fixed
- configure WordPress bench PHP memory

## [2.113.14] - 2026-06-02

### Fixed
- build phpunit recipes via wp-codebox

## [2.113.13] - 2026-06-02

### Fixed
- build WordPress bench recipes through WP Codebox

## [2.113.12] - 2026-06-02

### Fixed
- delegate wp-codebox apply preflight

## [2.113.11] - 2026-06-02

### Fixed
- delegate codebox agent tasks to upstream runner

## [2.113.10] - 2026-06-02

### Fixed
- use wp-codebox browser metrics CLI

## [2.113.9] - 2026-06-02

### Fixed
- delegate WP Codebox doctor checks upstream
- consume core bash preflight helper

## [2.113.8] - 2026-06-02

### Fixed
- expose WordPress quality helper paths

## [2.113.7] - 2026-06-02

### Fixed
- surface codebox preflight diagnostics

## [2.113.6] - 2026-06-02

### Fixed
- promote block quality probes

## [2.113.5] - 2026-06-02

### Fixed
- expose helper discovery for Node workloads

## [2.113.4] - 2026-06-02

### Fixed
- update Codebox agent task dependency

## [2.113.3] - 2026-06-02

### Fixed
- surface npm install failures in builds

## [2.113.2] - 2026-06-02

### Fixed
- consume Lab mappings and list Codebox bench workloads

## [2.113.1] - 2026-06-01

### Fixed
- preserve Codebox timeout artifacts

## [2.113.0] - 2026-06-01

### Added
- add WP Codebox runner doctor

## [2.112.1] - 2026-06-01

### Fixed
- add WP Codebox cache refresh helper
- support Codebox bench bootstrap files

## [2.112.0] - 2026-06-01

### Added
- pass through Codebox runtime overlays

### Fixed
- exempt nonstandard PHP fixers from audit conventions

## [2.111.1] - 2026-06-01

### Fixed
- respect component PHPStan config

## [2.111.0] - 2026-06-01

### Added
- pass Codebox runtime stack mounts

## [2.110.9] - 2026-06-01

### Fixed
- emit current lint finding sidecars

## [2.110.8] - 2026-06-01

### Fixed
- mount rig bench workloads in Codebox

## [2.110.7] - 2026-06-01

### Fixed
- pass Codebox provider paths from task config

## [2.110.6] - 2026-06-01

### Fixed
- make phpcs-ignore-fixer string-literal-aware so phpcs:enable is never injected into multi-line SQL

## [2.110.5] - 2026-06-01

### Fixed
- preserve Codebox timeout evidence
- bound Codebox agent task execution

## [2.110.4] - 2026-06-01

### Changed
- harden Codebox Codex secret redaction
- prove Codebox Codex task requests

## [2.110.3] - 2026-06-01

### Fixed
- route WordPress JS smoke test selections

## [2.110.2] - 2026-06-01

### Fixed
- pin eslint config resolution in worktrees

## [2.110.1] - 2026-06-01

### Changed
- add codebox agent task matrix smoke

## [2.110.0] - 2026-06-01

### Added
- add Codebox agent task executor provider

## [2.109.2] - 2026-06-01

### Fixed
- select plugin archive headers by target basename

## [2.109.1] - 2026-06-01

### Fixed
- allow agent CI issue reads

## [2.109.0] - 2026-05-31

### Added
- consume codebox diagnostics artifacts

## [2.108.15] - 2026-05-31

### Fixed
- reserve issue writes for app token

## [2.108.14] - 2026-05-31

### Fixed
- tag app token for issue writes

## [2.108.13] - 2026-05-31

### Fixed
- tag agent CI GitHub credentials

## [2.108.12] - 2026-05-31

### Fixed
- omit empty agent CI app profiles

## [2.108.11] - 2026-05-31

### Fixed
- reserve app token for extra repos

## [2.108.10] - 2026-05-31

### Fixed
- separate agent CI token env vars

## [2.108.9] - 2026-05-31

### Fixed
- prefer repository token for agent CI

## [2.108.8] - 2026-05-31

### Fixed
- request app token write permissions

## [2.108.7] - 2026-05-31

### Fixed
- fail agent ci on reported errors

## [2.108.6] - 2026-05-31

### Fixed
- activate agent CI runtime plugins

## [2.108.5] - 2026-05-31

### Fixed
- quiet skipped phpunit discovery

## [2.108.4] - 2026-05-31

### Fixed
- report datamachine agent auth mode

## [2.108.3] - 2026-05-31

### Fixed
- support file mounts in agent ci recipes

## [2.108.2] - 2026-05-31

### Fixed
- support static-source wp-codebox benches

## [2.108.1] - 2026-05-31

### Fixed
- label phpcs lint summary

## [2.108.0] - 2026-05-30

### Added
- share browser result shapes

## [2.107.0] - 2026-05-30

### Added
- add bootstrap timeline profiler helpers

## [2.106.1] - 2026-05-30

### Fixed
- remove legacy Playground runtime aliases

## [2.106.0] - 2026-05-30

### Added
- adapt page profiler to Codebox browser artifacts

### Changed
- cover Codebox admin page artifacts

### Fixed
- route PHP traces through WP Codebox
- require explicit fixture host route
- route fixtures through wp-codebox

## [2.105.9] - 2026-05-30

### Fixed
- retire native core-dev test runner

## [2.105.8] - 2026-05-30

### Fixed
- project wp-codebox apply artifacts into core contract

## [2.105.7] - 2026-05-30

### Fixed
- harden build helper installs

## [2.105.6] - 2026-05-30

### Fixed
- emit WordPress lint producer summaries

## [2.105.5] - 2026-05-30

### Fixed
- keep runner prelude self-contained

## [2.105.4] - 2026-05-30

### Fixed
- use archive install policy for WordPress deploys

## [2.105.3] - 2026-05-30

### Changed
- route fix results through typed sidecars
- use typed sidecar writer APIs

## [2.105.2] - 2026-05-30

### Changed
- Use shared runner prelude in extension runners

## [2.105.1] - 2026-05-30

### Changed
- Normalize extension fix result capture

## [2.105.0] - 2026-05-30

### Added
- consume manifest changed-test routing

## [2.104.3] - 2026-05-30

### Changed
- Add shared command capture helper

## [2.104.2] - 2026-05-30

### Changed
- Add generic settings accessors
- Use core helper for annotation sidecars
- share test result parser adapters

## [2.104.1] - 2026-05-30

### Fixed
- Fix Rust runner step fallback

## [2.104.0] - 2026-05-30

### Added
- expose admin page scenario profiler

### Changed
- Use core sidecar helpers in WordPress runners
- Route Playground validation through WP Codebox
- Fail non-actionable Codebox fanout success
- Stop strict comparison fixer rewrites
- Report Codebox browser memory comparisons
- Parse Codebox browser artifacts into bench metrics

## [2.103.1] - 2026-05-29

### Changed
- Revert "feat: support Codebox agent sandbox bench workloads (#872)"

## [2.103.0] - 2026-05-29

### Added
- support Codebox agent sandbox bench workloads

### Fixed
- resolve runner workspace tools
- pass WP Codebox task timeout into recipes
- avoid metadata-preserving WordPress deploy installs

## [2.102.48] - 2026-05-29

### Fixed
- persist runner workspace aliases

## [2.102.47] - 2026-05-29

### Fixed
- prefer runtime terminal bridge env

## [2.102.46] - 2026-05-29

### Fixed
- use WP Codebox bridge for agent WP-CLI

## [2.102.45] - 2026-05-29

### Fixed
- dispatch runtime WP-CLI compatibility commands

## [2.102.44] - 2026-05-29

### Fixed
- project plugin list inside agent runtime

## [2.102.43] - 2026-05-29

### Fixed
- keep wp eval in agent runtime

## [2.102.42] - 2026-05-29

### Fixed
- run agent WP-CLI tools inside runtime

## [2.102.41] - 2026-05-29

### Fixed
- preserve wp-codebox fanout failure evidence

## [2.102.40] - 2026-05-29

### Fixed
- omit incomplete wp-gym replay projections

## [2.102.39] - 2026-05-29

### Fixed
- keep runner PR publication out of task tools

## [2.102.38] - 2026-05-29

### Fixed
- project wp-gym fields into sealed artifacts

## [2.102.37] - 2026-05-29

### Fixed
- declare WP Codebox seed excludes

## [2.102.36] - 2026-05-29

### Fixed
- tolerate array-shaped eval run metadata

## [2.102.35] - 2026-05-29

### Changed
- Allow partial WP Codebox fanout apply
- Add agent runner evidence artifacts

### Fixed
- avoid pipefail-sensitive terminal tokens

## [2.102.34] - 2026-05-29

### Changed
- Route WP Codebox artifacts by workspace root

## [2.102.33] - 2026-05-29

### Changed
- Seed orchestrator workspaces for WP Codebox audit fanout

## [2.102.32] - 2026-05-29

### Changed
- Report WP Codebox artifact apply failures

## [2.102.31] - 2026-05-29

### Fixed
- attach runner metrics to wp codebox fanout

## [2.102.30] - 2026-05-28

### Fixed
- complete wp codebox no-op outcomes

## [2.102.29] - 2026-05-28

### Fixed
- accept wp codebox artifact outcomes

## [2.102.28] - 2026-05-28

### Fixed
- preserve wp codebox fanout outcomes

## [2.102.27] - 2026-05-28

### Changed
- Install Composer deps for cloned validation dependencies

## [2.102.26] - 2026-05-28

### Fixed
- pass WP Codebox max turns setting

## [2.102.25] - 2026-05-28

### Fixed
- group wp codebox audit remediation

## [2.102.24] - 2026-05-28

### Changed
- Allow no-change agent runs without PR requirement

## [2.102.23] - 2026-05-28

### Changed
- Read nested PR evidence metadata

## [2.102.22] - 2026-05-28

### Changed
- Read nested transcript artifacts in runner evidence

## [2.102.21] - 2026-05-28

### Fixed
- fan out wp codebox audit findings

## [2.102.20] - 2026-05-28

### Changed
- Handle nested transcript artifacts

## [2.102.19] - 2026-05-28

### Fixed
- bound wp codebox fanout tasks

## [2.102.18] - 2026-05-28

### Fixed
- rely on core wp ai client in agent ci

## [2.102.17] - 2026-05-28

### Changed
- Validate live-run wp-gym eval rows

## [2.102.16] - 2026-05-28

### Changed
- Project agent runs to wp-gym eval rows
- Run WP Codebox verifier and policy checks

## [2.102.15] - 2026-05-28

### Fixed
- run wp codebox fanout concurrently

## [2.102.14] - 2026-05-28

### Fixed
- apply wp codebox fanout patches

## [2.102.13] - 2026-05-27

### Changed
- Emit agent run evidence references

## [2.102.12] - 2026-05-27

### Changed
- Skip PHP AI Client as WP Codebox plugin

## [2.102.11] - 2026-05-27

### Fixed
- propagate wp codebox fanout failures

## [2.102.10] - 2026-05-27

### Fixed
- fail wp codebox fanout on task errors

## [2.102.9] - 2026-05-27

### Changed
- share bash version preflight

### Fixed
- align runner step fallback with core

## [2.102.8] - 2026-05-27

### Fixed
- Fix WP Codebox provider plugin main file detection

## [2.102.7] - 2026-05-27

### Fixed
- keep streamed fanout stderr deterministic

## [2.102.6] - 2026-05-27

### Fixed
- format only scoped files

## [2.102.5] - 2026-05-27

### Fixed
- stream WP Codebox audit fanout progress

## [2.102.4] - 2026-05-27

### Fixed
- persist WP Codebox fanout runs incrementally
- keep WP Codebox fanout artifacts external

## [2.102.3] - 2026-05-27

### Fixed
- normalize WP Codebox runner plugin slugs

## [2.102.2] - 2026-05-26

### Fixed
- mount wp-codebox audit repo as workspace

## [2.102.1] - 2026-05-26

### Fixed
- route wp-codebox audit fanout through task runner

## [2.102.0] - 2026-05-26

### Added
- route audit fanout through refactor source

### Changed
- Run fanout tasks through WP Codebox recipes

### Fixed
- accept generic refactor source results

## [2.101.1] - 2026-05-26

### Changed
- Execute audit fanout through WP Codebox

## [2.101.0] - 2026-05-26

### Added
- add WP Codebox audit fanout planner

### Fixed
- tighten audit fanout branch slugs
- harden WP Codebox audit apply-back metadata

## [2.100.9] - 2026-05-24

### Fixed
- handle large WordPress lint sidecars

## [2.100.8] - 2026-05-22

### Fixed
- exempt callback policy adapters from interface audits

## [2.100.7] - 2026-05-22

### Fixed
- filter WordPress ability CLI boilerplate
- ignore placeholder doc references

## [2.100.6] - 2026-05-22

### Fixed
- skip API helper roles in registration audit

## [2.100.5] - 2026-05-22

### Fixed
- reduce ability helper naming noise

## [2.100.4] - 2026-05-22

### Fixed
- make coverage completeness audit advisory
- ignore i18n text domains in slug audit

## [2.100.3] - 2026-05-21

### Fixed
- skip non-php files in php fixers

## [2.100.2] - 2026-05-21

### Fixed
- install wp-codebox from release artifacts

## [2.100.1] - 2026-05-21

### Fixed
- omit optional wp-codebox setup deps

## [2.100.0] - 2026-05-21

### Added
- add scenario verifier hooks

## [2.99.2] - 2026-05-21

### Fixed
- classify wordpress changed-since registration drift

## [2.99.1] - 2026-05-21

### Fixed
- pass multisite mode to wp-codebox tests

## [2.99.0] - 2026-05-21

### Added
- declare ci reproduction profiles

## [2.98.0] - 2026-05-21

### Added
- run core-dev tests through wp-codebox

## [2.97.6] - 2026-05-21

### Fixed
- lock wordpress npm dependencies

## [2.97.5] - 2026-05-21

### Fixed
- avoid activating php ai client in wp-codebox

## [2.97.4] - 2026-05-21

### Fixed
- mount default openai runtime for wp-codebox agents
- map host bundle paths for wp-codebox agents

## [2.97.3] - 2026-05-21

### Fixed
- fail wp-codebox tests on bootstrap errors

## [2.97.2] - 2026-05-21

### Fixed
- accept opened agent PR as success

## [2.97.1] - 2026-05-21

### Fixed
- mount wordpress extension in wp-codebox tests

## [2.97.0] - 2026-05-20

### Added
- expose terminal action workflow input

## [2.96.12] - 2026-05-20

### Fixed
- remove legacy playground setup

## [2.96.11] - 2026-05-20

### Fixed
- stop mounting phpunit runner
- pass phpunit wrapper host path

## [2.96.10] - 2026-05-20

### Fixed
- pass phpunit args to wp-codebox

## [2.96.9] - 2026-05-20

### Fixed
- mount wp-codebox phpunit wrapper

## [2.96.8] - 2026-05-20

### Fixed
- use wp-codebox phpunit recipe command

## [2.96.7] - 2026-05-20

### Fixed
- run phpunit through wp-codebox recipes

## [2.96.6] - 2026-05-20

### Fixed
- normalize wp-codebox bench results

## [2.96.5] - 2026-05-20

### Fixed
- run agents through wp-codebox recipes

## [2.96.4] - 2026-05-20

### Fixed
- pass app token to runner workspace clones

## [2.96.3] - 2026-05-20

### Fixed
- generate wp-codebox bench recipes

## [2.96.2] - 2026-05-20

### Fixed
- remove legacy playground runners

## [2.96.1] - 2026-05-20

### Fixed
- route bench settings through wp-codebox

## [2.96.0] - 2026-05-20

### Added
- run basic benches through wp-codebox

## [2.95.7] - 2026-05-20

### Fixed
- install wp-codebox during setup

## [2.95.6] - 2026-05-20

### Fixed
- default tests to wp-codebox

## [2.95.5] - 2026-05-20

### Fixed
- preserve scoped validation dependencies

## [2.95.4] - 2026-05-20

### Fixed
- report validation dependency provenance

## [2.95.3] - 2026-05-20

### Fixed
- require wp-codebox agent runner

## [2.95.2] - 2026-05-20

### Fixed
- verify deployed artifact paths robustly

## [2.95.1] - 2026-05-20

### Fixed
- suppress empty PHPStan raw output

## [2.95.0] - 2026-05-20

### Added
- add wp-codebox test runner mounts

## [2.94.0] - 2026-05-20

### Added
- parse wp-codebox test artifacts

## [2.93.0] - 2026-05-20

### Added
- add wp-codebox test runtime

## [2.92.0] - 2026-05-20

### Added
- wire wp-codebox agent runtime

## [2.91.0] - 2026-05-19

### Added
- add wp-codebox apply adapter

## [2.90.5] - 2026-05-19

### Fixed
- surface wp-codebox agent artifacts

## [2.90.4] - 2026-05-19

### Fixed
- verify deploy artifacts

## [2.90.3] - 2026-05-19

### Changed
- Cover WP Codebox agent runner adapter

## [2.90.2] - 2026-05-19

### Changed
- Add WP Codebox agent runner adapter

## [2.90.1] - 2026-05-18

### Fixed
- expose artifact PRs in engine data

## [2.90.0] - 2026-05-17

### Added
- mirror release ZIP to a CORS-friendly branch

## [2.89.0] - 2026-05-17

### Added
- add release.package and release.publish actions

## [2.88.1] - 2026-05-16

### Fixed
- accept completion outcome agent runs

## [2.88.0] - 2026-05-16

### Added
- allow Datamachine agent CI without directives

## [2.87.0] - 2026-05-16

### Added
- bridge agent terminal actions into Datamachine
- add host terminal actions

## [2.86.1] - 2026-05-15

### Fixed
- prefer app token for agent GitHub writes

## [2.86.0] - 2026-05-15

### Added
- export non-workspace episode replay JSONL

## [2.85.2] - 2026-05-15

### Fixed
- pass wp cli globals before commands

## [2.85.0] - 2026-05-15

### Added
- seal datamachine eval replay artifacts

## [2.84.1] - 2026-05-14

### Fixed
- define PLUGIN_SLUG early so composer-test fallback works without tests/ dir
- initialize playground plugin slug before composer fallback

## [2.84.0] - 2026-05-14

### Added
- declare content deploy path root

## [2.83.0] - 2026-05-13

### Added
- attribute REST request callers

## [2.82.0] - 2026-05-13

### Added
- suggest REST preload declarations

## [2.81.0] - 2026-05-13

### Added
- expose REST preload checks

## [2.80.0] - 2026-05-13

### Added
- diagnose REST preload misses

## [2.79.0] - 2026-05-13

### Added
- evaluate general rule results

## [2.78.0] - 2026-05-13

### Added
- preserve eval rule metadata

## [2.77.1] - 2026-05-13

### Fixed
- support block theme builds

## [2.77.0] - 2026-05-13

### Added
- add canonical agent eval artifact

## [2.76.0] - 2026-05-13

### Added
- fingerprint agent eval inputs
- support frame readiness functions
- expose phased page readiness

## [2.75.6] - 2026-05-12

### Fixed
- merge child completion outcomes

## [2.75.5] - 2026-05-12

### Changed
- guard read-only lint from phpcbf
- pin PHPStan baseline and level behavior

## [2.75.4] - 2026-05-12

### Fixed
- mark empty PHPUnit discovery as skipped

## [2.75.3] - 2026-05-12

### Fixed
- refresh runner PR summaries after grading

## [2.75.2] - 2026-05-12

### Fixed
- report empty PHPUnit discovery

## [2.75.1] - 2026-05-12

### Fixed
- Fix data-machine dependency resolution for scoped PHPStan

## [2.75.0] - 2026-05-12

### Added
- declare structured sidecar capabilities

## [2.74.2] - 2026-05-12

### Changed
- Template runner workspace fallback PRs

## [2.74.1] - 2026-05-12

### Changed
- centralize shared profiler defaults

## [2.74.0] - 2026-05-12

### Added
- support scoped runner workspace roots

## [2.73.0] - 2026-05-12

### Added
- add admin page sweep summaries

## [2.72.0] - 2026-05-12

### Added
- support opaque runner workspace aliases

## [2.71.1] - 2026-05-12

### Fixed
- consume generic audit detector contracts

## [2.71.0] - 2026-05-12

### Added
- add declarative browser interactions

## [2.70.0] - 2026-05-12

### Added
- add REST budgets and matrix profiling
- add profiling fixture setup hooks

### Fixed
- align budget findings with core schema
- budget full REST payload sizes

## [2.69.1] - 2026-05-12

### Fixed
- import agent before execute workflows

## [2.69.0] - 2026-05-12

### Added
- enrich agent artifact pull requests

## [2.68.1] - 2026-05-12

### Fixed
- make job artifact export opt-in

## [2.68.0] - 2026-05-12

### Added
- run agent execute-workflow payloads

## [2.67.3] - 2026-05-12

### Fixed
- isolate matrix artifact branches
- export agent job artifacts to PRs

## [2.67.2] - 2026-05-12

### Fixed
- preserve repository token for agent artifacts

## [2.67.1] - 2026-05-12

### Fixed
- tune audit convention noise

## [2.67.0] - 2026-05-12

### Added
- capture REST response samples

## [2.66.1] - 2026-05-12

### Fixed
- authenticate bundle repo clones

## [2.66.0] - 2026-05-11

### Added
- add hidden agent workspace capture

## [2.65.1] - 2026-05-11

### Fixed
- drain Data Machine child jobs

## [2.65.0] - 2026-05-11

### Added
- add block theme quality probe

## [2.64.0] - 2026-05-11

### Added
- emit playground bench artifacts
- add playground scenario manifests

## [2.63.0] - 2026-05-11

### Added
- report WordPress REST network diffs

## [2.62.0] - 2026-05-11

### Added
- add data machine agent replay bundles

## [2.61.0] - 2026-05-11

### Added
- define playground grader reward schema
- support custom agent CI provider plugins

## [2.60.6] - 2026-05-11

### Fixed
- stop deriving runner workspace fallback prs

## [2.60.5] - 2026-05-11

### Fixed
- support engine data jq expressions

## [2.60.4] - 2026-05-11

### Fixed
- finalize runner workspace fallback prs

## [2.60.3] - 2026-05-11

### Fixed
- omit empty fallback pr base

## [2.60.2] - 2026-05-11

### Fixed
- report fallback pr errors

## [2.60.1] - 2026-05-11

### Fixed
- collect runner workspace writes

## [2.60.0] - 2026-05-11

### Added
- correlate WordPress timings by browser phase
- include default agent runtime dependencies

## [2.59.0] - 2026-05-11

### Added
- provision runner-owned agent worktrees
- recommend page profiler gates

## [2.58.0] - 2026-05-11

### Added
- report unused REST preload cost

## [2.57.0] - 2026-05-11

### Added
- add wp-admin page scenarios

### Fixed
- allow custom admin page scenarios

## [2.56.0] - 2026-05-11

### Added
- capture REST preload waterfalls

## [2.55.0] - 2026-05-11

### Added
- expose agent CI post-run hooks

## [2.54.0] - 2026-05-11

### Added
- expose agent CI engine data keys

## [2.53.0] - 2026-05-11

### Added
- expose agent CI runner extensions

## [2.52.5] - 2026-05-11

### Fixed
- reuse existing fallback agent pull requests

## [2.52.4] - 2026-05-10

### Added
- diagnose page profile bottlenecks

### Fixed
- attach agent artifacts to real pull requests

## [2.52.3] - 2026-05-10

### Fixed
- detect current-run agent pull requests

## [2.52.2] - 2026-05-10

### Fixed
- allow bundled prompts in agent CI

## [2.52.1] - 2026-05-10

### Fixed
- materialize agent CI transcript content

## [2.52.0] - 2026-05-10

### Added
- add WordPress page profiler helpers

## [2.51.9] - 2026-05-10

### Fixed
- open fallback PR for required agent runs

## [2.51.8] - 2026-05-10

### Fixed
- preserve agent flow prompts in runner

## [2.51.7] - 2026-05-10

### Fixed
- report Data Machine agent workload errors

## [2.51.6] - 2026-05-10

### Fixed
- fail core lint on analyzer failures

## [2.51.5] - 2026-05-10

### Fixed
- allow agent completion outcomes to satisfy CI

## [2.51.4] - 2026-05-10

### Changed
- Make Data Machine agent artifact export configurable

## [2.51.3] - 2026-05-10

### Changed
- Export Data Machine bundle artifacts

## [2.51.2] - 2026-05-10

### Fixed
- classify nested agent tool results

## [2.51.1] - 2026-05-10

### Fixed
- fail agent writes without PRs

## [2.51.0] - 2026-05-10

### Added
- add shared Data Machine agent bundle validator

## [2.50.1] - 2026-05-10

### Fixed
- persist Playground plugin activation state

## [2.50.0] - 2026-05-10

### Added
- add engine data extraction helper
- add generic ci-driver plugin fixture

## [2.49.5] - 2026-05-10

### Fixed
- mount external Data Machine agent bundles

## [2.49.4] - 2026-05-10

### Fixed
- force Data Machine agent tool parameters

## [2.49.3] - 2026-05-10

### Fixed
- support reusable Data Machine agent bundles

## [2.49.2] - 2026-05-10

### Fixed
- wait for Data Machine agent retries

## [2.49.1] - 2026-05-09

### Fixed
- bootstrap Data Machine runner helpers

## [2.49.0] - 2026-05-09

### Added
- add Data Machine runner tool recorders

## [2.48.0] - 2026-05-09

### Added
- add Data Machine runner bootstrap steps

## [2.47.0] - 2026-05-09

### Added
- add generic Data Machine agent runner

## [2.46.0] - 2026-05-08

### Added
- validate Playground blueprints

## [2.45.0] - 2026-05-08

### Added
- mount dependency files in Playground

## [2.44.21] - 2026-05-08

### Fixed
- render playground config defines first

## [2.44.20] - 2026-05-08

### Fixed
- skip dependency drop-ins during playground load

## [2.44.19] - 2026-05-08

### Changed
- name dependency resolver helpers

## [2.44.18] - 2026-05-08

### Fixed
- allow disabling bench warmup

## [2.44.17] - 2026-05-08

### Fixed
- preserve resolved dependency order

## [2.44.16] - 2026-05-08

### Fixed
- load transitive dependencies first

## [2.44.15] - 2026-05-08

### Fixed
- replay ability init after deferred bootstrap
- skip resolved dependency slugs

## [2.44.14] - 2026-05-08

### Fixed
- merge prepared dependency paths

## [2.44.13] - 2026-05-08

### Fixed
- preserve prepared validation deps

## [2.44.12] - 2026-05-08

### Fixed
- defer plugin runtime callbacks during install

## [2.44.11] - 2026-05-08

### Fixed
- preserve playground JSON template payloads

## [2.44.10] - 2026-05-08

### Fixed
- run deferred init after activation

## [2.44.9] - 2026-05-07

### Fixed
- preserve bench env JSON replacements

## [2.44.8] - 2026-05-07

### Fixed
- surface WP-CLI failure output

## [2.44.7] - 2026-05-07

### Fixed
- seed WP-CLI prompt config

## [2.44.6] - 2026-05-07

### Fixed
- exempt == null from eqeqeq rule

## [2.44.5] - 2026-05-07

### Fixed
- use latest Playground CLI

## [2.44.4] - 2026-05-07

### Fixed
- skip wp_filesystem rewrite in test files and fix Elvis-operator expansion

## [2.44.3] - 2026-05-07

### Fixed
- pin Playground CLI dependency

## [2.44.2] - 2026-05-07

### Fixed
- give workload wp-cli steps the bundled WP-CLI command surface

## [2.44.1] - 2026-05-07

### Fixed
- route bench dump_diagnostics to stderr so CI failures surface

## [2.44.0] - 2026-05-07

### Added
- correlate browser resource timings with request profiler

## [2.43.1] - 2026-05-07

### Fixed
- allow Playground login self-redirect readiness

## [2.43.0] - 2026-05-07

### Added
- add Playground HTTP readiness helper

## [2.42.1] - 2026-05-07

### Fixed
- escape sed replacement metacharacters in Playground bench/test runners

## [2.42.0] - 2026-05-07

### Added
- add WordPress request profiler helper

## [2.41.4] - 2026-05-06

### Fixed
- replay deferred init callbacks in hook context

## [2.41.3] - 2026-05-06

### Fixed
- configure playground core version

## [2.41.2] - 2026-05-06

### Fixed
- load blueprint plugins for bench workloads

## [2.41.1] - 2026-05-06

### Fixed
- dedupe playground dependency mounts

## [2.41.0] - 2026-05-06

### Added
- defer plugin activation until after wp-phpunit install (#431)
- declare lockfile_paths for autofix drift resolution
- configurable Playground bench workloads
- add post-write validate and format scripts

### Fixed
- declare WP-CLI command output recognizers
- forward playground phpunit args
- tighten option-scope-drift detector for single-site plugins
- anchor constant-backed slug detector to real class declarations (#425)
- load bench deps before plugins_loaded fires (#426)
- refresh stale frontend dependencies
- split auth and policy audit roles
- split artifact audit role
- rename wp-only fixture so role-tag splitting keeps it scanned
- split audit roles + curate dead-guard known symbols
- tune audit detector context
- skip eslint when no js files
- exclude prefixed vendor dirs from lint

## [2.39.2] - 2026-05-01

### Fixed
- add wordpress-stubs to scanFiles so host-smoke shims cannot shadow real WP signatures
- resolve transitive validation dependencies

## [2.39.1] - 2026-05-01

### Fixed
- split lint profiles by file role

## [2.39.0] - 2026-05-01

### Added
- normalize test failure sidecar

## [2.38.0] - 2026-05-01

### Added
- enrich lint findings sidecar

## [2.37.1] - 2026-05-01

### Fixed
- run composer tests when PHPUnit discovery is empty

## [2.37.0] - 2026-04-30

### Added
- add fingerprint metadata to grammars

## [2.36.0] - 2026-04-30

### Added
- declare manifest routing metadata

## [2.35.0] - 2026-04-30

### Added
- own requested audit detectors

## [2.34.2] - 2026-04-30

### Fixed
- tighten PHPStan API stubs

## [2.34.1] - 2026-04-30

### Fixed
- exclude non-runtime files from full PHPStan lint

## [2.34.0] - 2026-04-30

### Added
- emit browser bench target metadata

## [2.33.0] - 2026-04-29

### Added
- declare deploy safety policy

### Fixed
- emit runtime dispatch metadata

## [2.32.0] - 2026-04-29

### Added
- provide dead-guard known symbols

## [2.31.0] - 2026-04-29

### Added
- add trace runner support

## [2.30.15] - 2026-04-29

### Fixed
- route changed smoke files to host backend

## [2.30.14] - 2026-04-29

### Fixed
- log playground install diagnostics
- defer install-time plugin callbacks

## [2.30.13] - 2026-04-29

### Fixed
- load playground test plugins during bootstrap

## [2.30.12] - 2026-04-29

### Changed
- cover scoped eslint file filtering

## [2.30.11] - 2026-04-29

### Fixed
- route standalone smoke files

## [2.30.10] - 2026-04-29

### Fixed
- prepare Playground test schema

## [2.30.9] - 2026-04-29

### Fixed
- forward PHPUnit args in Playground tests

## [2.30.8] - 2026-04-29

### Fixed
- skip non-js scoped eslint files

## [2.30.7] - 2026-04-29

### Fixed
- handle absolute PHPStan scope paths
- preserve PHPStan context for scoped lint

## [2.30.6] - 2026-04-28

### Fixed
- respect scoped lint and test files

## [2.30.5] - 2026-04-28

### Fixed
- load runtime context for scoped PHPStan
- scope lint profile to runtime files

## [2.30.4] - 2026-04-28

### Fixed
- support host smoke test backend

## [2.30.3] - 2026-04-28

### Fixed
- classify empty PHPUnit discovery
- quiet stale Playground temp ENOENT noise
- preserve PHPStan temp config suffixes

## [2.30.2] - 2026-04-27

### Fixed
- remove duplicate test config

## [2.30.1] - 2026-04-27

### Fixed
- resolve Playground extension mount paths

## [2.30.0] - 2026-04-27

### Added
- declare drift selection config

## [2.29.0] - 2026-04-27

### Added
- declare cli auto flags

## [2.28.0] - 2026-04-27

### Added
- add component env detector

## [2.27.2] - 2026-04-27

### Changed
- use shared Homeboy helpers

## [2.27.1] - 2026-04-27

### Fixed
- adopt shared resolve context

## [2.27.0] - 2026-04-27

### Added
- declare remote path inference rules

## [2.26.1] - 2026-04-27

### Fixed
- seed lint runner plugin path

## [2.26.0] - 2026-04-27

### Added
- support persisted bench site scenarios

## [2.25.0] - 2026-04-27

### Added
- detect mock-over-fixture test smells

## [2.24.0] - 2026-04-27

### Added
- support core-dev component shape

## [2.23.2] - 2026-04-27

### Fixed
- fail lint runner on reported issues

## [2.23.1] - 2026-04-27

### Fixed
- lock extension deps to supported PHP floor

## [2.23.0] - 2026-04-27

### Added
- preserve bench workload metrics

## [2.22.0] - 2026-04-27

### Added
- support list-only scenario discovery

## [2.21.0] - 2026-04-27

### Added
- filter bench workloads

## [2.20.2] - 2026-04-26

### Fixed
- scope PHPStan lint targets

## [2.20.1] - 2026-04-26

### Fixed
- keep extension test paths out of component discovery

## [2.20.0] - 2026-04-26

### Added
- run rig-declared extra workloads

## [2.19.0] - 2026-04-26

### Added
- feat(wordpress-bench): surface bootstrap stage timings as __bootstrap scenario

## [2.18.1] - 2026-04-26

### Fixed
- repair lint runner tool resolution

## [2.18.0] - 2026-04-25

### Added
- bench_env passthrough for host-shell vars into Playground

## [2.17.1] - 2026-04-25

### Fixed
- plugin slug honors HOMEBOY_COMPONENT_ID instead of basename

## [2.17.0] - 2026-04-25

### Added
- wp_config_defines setting for per-component wp-config additions (#247)

## [2.16.1] - 2026-04-25

### Fixed
- use BSD-compatible mktemp templates

## [2.16.0] - 2026-04-25

### Added
- bench shared-state + concurrency contract

## [2.15.0] - 2026-04-25

### Added
- multi-line comment style sniff (closes #239)

## [2.14.0] - 2026-04-25

### Added
- add bench capability dispatcher (Phase 4 of #214)

## [2.13.1] - 2026-04-25

### Changed
- extract Playground bootstrap helpers into shared lib

## [2.13.0] - 2026-04-24

### Added
- PHPStan level 7 + include tests + fix baseline integration

## [2.12.0] - 2026-04-24

### Added
- surface auto-fixable lint findings as prominent CTA

## [2.11.0] - 2026-04-23

### Added
- retire host-PHP test backend — Playground only (Phase 3 of #214)

## [2.10.18] - 2026-04-23

### Changed
- replace wp plugin/theme install with pure unzip + atomic rename

## [2.10.17] - 2026-04-23

### Changed
- playground db.php drop-in coexistence — fixture + smoke test

## [2.10.16] - 2026-04-23

### Changed
- playground test discovery — recursive + phpunit.xml.dist-aware

## [2.10.15] - 2026-04-23

### Changed
- playground diagnostics — structured stage logging + classified failures

## [2.10.14] - 2026-04-23

### Changed
- add Playground as opt-in test backend (Phase 1 of #214)

## [2.10.13] - 2026-04-20

### Fixed
- extend hook_callbacks coverage to all WP registration patterns (homeboy#1149)

## [2.10.12] - 2026-04-19

### Fixed
- correct database default docs (#206) + bypass PHPStan parallel worker crash (#207)

## [2.10.11] - 2026-04-18

### Fixed
- make HOMEBOY_FIX_ONLY the single auto-fix contract for all runners (#1145)

## [2.10.10] - 2026-04-18

### Fixed
- allow leading whitespace on top-level namespace/class/use (#1134)

## [2.10.9] - 2026-04-18

### Fixed
- macOS portability — replace grep -P with sed, add bash 4+ gate to test-runner (#1144, #1146)

## [2.10.8] - 2026-04-09

### Changed
- Add FS_CHMOD and FS_METHOD constants to test wp-tests-config

## [2.10.7] - 2026-04-07

### Fixed
- load plugins at muplugins_loaded instead of plugins_loaded in test bootstrap

## [2.10.6] - 2026-04-04

### Fixed
- PSR-4 aware trait placement + body comparison guard

## [2.10.5] - 2026-04-02

### Fixed
- enable post-deploy permission fix for WordPress plugins and themes

## [2.10.4] - 2026-03-23

### Fixed
- atomic swap deploy with backup-before-replace for plugins and themes

## [2.10.3] - 2026-03-23

### Fixed
- strengthen autofixer semantic safety and framework awareness

## [2.10.2] - 2026-03-22

### Fixed
- use .homeboy-build/ staging dir to avoid build/ collision with npm output (fixes #169)
- auto-detect PHP version from Requires PHP header for PHPStan (fixes #178)

## [2.10.1] - 2026-03-21

### Fixed
- rename extracted zip folder to match remote_path basename (fixes #176)

## [2.10.0] - 2026-03-21

### Added
- independent component versioning and continuous release for each extension
- add field_assertion_template for Rust and PHP
- add field_pattern for struct/class property extraction (#818)
- add type_constructors and assertion_templates for Rust and PHP (#818)
- add php -l syntax validation gate for post-write safety
- write lint findings sidecar for categorized issues
- add [contract] grammar for PHP test generation
- add call_sites to fingerprint output (#824)
- audit reference dependencies — resolve WP core + plugin deps
- add git-clone fallback for CI dependency resolution
- auto-discover dependencies from Requires Plugins header
- emit fix plan sidecars for lint and test
- handle HOMEBOY_CHANGED_TEST_FILES for scoped test runs
- write test infrastructure fix results to HOMEBOY_FIX_RESULTS_FILE sidecar
- write structured fix results to HOMEBOY_FIX_RESULTS_FILE sidecar
- emit type_names in fingerprint output
- add crossref extension script for test/production hook analysis
- WP alternatives + WP Filesystem fixers
- add 4 PHPCS auto-fixers for silenced errors, empty catches, readdir loops, and commented code
- add WordPress-aware unused parameter fixer
- add 4 new auto-fixers for PHPCS violations
- support generic npm build scripts
- language grammar files for structural regex engine
- test output parsers for baseline ratchet and failure analysis
- write test results JSON for homeboy test baseline
- add code coverage collection to test runners
- annotation sidecar JSON for CI inline review
- add test_mapping config to Rust and WordPress extensions
- add extends, visibility, properties, hooks to fingerprint
- auto-detect common namespace prefix and tab-aware indentation
- add refactor script with parse_items + extract_shared
- add method_hashes and structural_hashes to PHP fingerprint
- Add fingerprint scripts for Rust and WordPress extensions
- add post:deploy hooks for plugin activation and cache flush
- add since_tag config for @since placeholder replacement
- support HOMEBOY_STEP/HOMEBOY_SKIP for step filtering
- add cleanup_paths to wordpress, nodejs, and rust modules
- granular audit_feature_patterns for WordPress module
- add audit_feature_patterns for undocumented feature detection
- detect and warn about conflicting local test infrastructure
- add PHPStan static analysis integration
- add lint/test config and reorganize scripts
- add autoload error detection before PHPUnit
- add ESLint runner, Swift module, and documentation
- auto-detect text domain from plugin header
- add polyfills dependency, local file detection, build overrides
- add PHPUnit test infrastructure with SQLite support
- add deploy verification, version patterns, and build config

### Changed
- extract bridge framework, delete stale runtime helpers
- wordpress v2.9.0
- add parallel processing to PHPCS/PHPCBF in lint runner
- extract shared helpers for context resolution and component detection
- v2.9.1
- v2.7.0
- share runner step filtering
- split PHPUnit failure parsing into modular parsers
- v2.6.0
- resolve conflicts with main (PR #82 results parsers)
- Add dead code fields to Rust and WordPress fingerprint scripts
- v2.2.1
- Add feature_context rules and richer templates to Rust and WordPress extensions
- Add audit doc config (feature_labels, doc_targets) to WordPress and Rust extensions
- rename modules to extensions across repo
- v2.1.0
- migrate all module manifests to grouped capability structure
- Refactor script organization and update WordPress module configuration
- rebuilt wordpress testing structure for theme support... modularized for scalability and maintainability
- pre-release changes
- finally fixed ongoing blank return 126 code from overly large output
- updated claude rule
- agent tools module added
- Extract shared fixer helper with directory exclusions
- added more automated lint fixers
- Add PHPCS/PHPCBF vendor packages and test infrastructure
- Add in_array strict and short ternary fixers, enhance Yoda fixer
- Add Yoda condition fixer and enhanced lint runner
- added universal build script for wordpress projects.
- added deploy override to wordpress module for reliability during deployment time
- convert module configs to snake_case keys
- Initial commit

### Fixed
- run plugin entry-file load in subprocess to survive fatals
- include PHPStan findings in lint baseline ratchet
- make frontend build non-fatal for PHP-primary plugins
- seed changelogs with current versions for homeboy release
- add skip_test_patterns — exclude JS/JSX/CSS and admin UI from PHP test mapping
- add hook callbacks to internal_calls in fingerprinter
- deploy safety and PHP version preflight
- improve lint safety — PHPStan-safe noops, param rename guardrails, critical-only checks, text domain fixer
- load local WordPress validation dependencies
- add testdox fallback parser for crashed PHPUnit runs
- smart PHPUnit exit code handling when all tests pass
- run reserved-param-fixer on full plugin path for cross-file safety
- reduce audit false positives in PHP fingerprint extraction
- update PHP 8 named argument call sites when renaming reserved params
- auto-detect MySQL credentials from wp-config.php
- skip comment lines in WP filesystem fixer
- prevent WP filesystem fixer from re-replacing already-fixed calls
- empty-catch fixer uses unset() + auto-detect PHP version from composer.json
- expand yoda and short-ternary fixers to cover real-world patterns
- reinstall npm deps when expected local bin is missing
- fix(wordpress-tests): align mysql default database with CI service
- fix(wordpress-tests): default MySQL host to TCP for CI reliability
- avoid replaying full PHPUnit output on failure
- database_type default should be 'auto' not 'sqlite'
- add REGEXP user function for MySQL compatibility in SQLite
- add query filter + SQL_CALC_FOUND_ROWS emulation to SQLite driver
- SQLite driver — depth-counting CREATE TABLE parser + ON DUPLICATE KEY translation
- SQLite driver — strip ON UPDATE CURRENT_TIMESTAMP, implement DESCRIBE/SHOW TABLES/SHOW INDEX
- SQLite test backend + bundle WP-CLI for test environment
- downgrade doctrine/instantiator for PHP 8.2 compat
- replace --threads CLI flag with neon config for PHPStan 2.x
- remove auto-activate from post:deploy hook
- SQLite DDL translation, db.php cleanup, and zero-test detection
- prevent wp_not_installed() from killing PHPUnit process
- include css, ts, js, json in WordPress file_extensions
- rename HOMEBOY_MODULE_PATH env var to HOMEBOY_EXTENSION_PATH in build scripts
- use HOMEBOY_COMPONENT_ID for build artifact naming (#227)
- Fix PHPUnit test discovery — drop broken XML config
- auto-detect MySQL for test runner, fix SQLite driver
- stream PHPUnit output instead of capturing into variable
- handle permission-denied when cleaning stale build artifacts
- restore PHPUnit test output visibility
- auto-detect CPU count and retry single-threaded on PHPStan parallel worker failure
- resolve minimatch ReDoS vulnerability via npm override
- check for pdo_sqlite extension before running SQLite-backed tests
- remove unconditional bootstrapFiles from phpstan.neon.dist (fixes #27)
- bump PHPStan memory limit from 1G to 2G (fixes #25)
- fix ESLint path, PHPUnit output buffering, and MySQL config params
- skip tests by default during builds
- download WordPress on demand instead of bundling
- update test-runner.sh path in build script
- remove /src from default excludes and add PSR-4 validation
- add missing WordPress function stubs to validate-autoload.php
- add failure tracking and summary to build output
- add missing WordPress stubs for autoload validation
- standardize lint behavior and add theme support to autoload validation
- run eslint from plugin directory for correct import resolution
- add WordPress function stubs to autoload validation
- lint improvements and bash 4+ compatibility check
- fixing automated builds
- fixed wordpress build script to handle nested blocks, also updated modules providing cli tools to support direct execution
- use {} instead of {{}} in verify_command for find -exec

## [2.9.0] - 2026-03-21

### Added
- Initial independent component release
