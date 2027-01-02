# Changelog

All notable changes to Homeboy CLI are documented in this file.

(This file is embedded into the CLI binary and is also viewable via `homeboy changelog`.)

## [0.580.24] - 2027-01-02

### Changed
- resolve shared dependencies with the same features for every package

## [0.580.23] - 2027-01-02

### Changed
- don't check out the candidate on the controller for Lab gates

## [0.580.22] - 2027-01-02

### Changed
- add only the new commits to the cached gate history when the base moves

## [0.580.21] - 2027-01-02

### Changed
- fetch a pinned extension's source once per host

## [0.580.20] - 2027-01-02

### Changed
- ask origin for the base branch once before the agent and once after
- read the installed Homeboy build from the daemon, not with a process per check

## [0.580.19] - 2027-01-02

### Changed
- read the installed Homeboy build from the daemon, not with a process per check

## [0.580.18] - 2027-01-02

### Changed
- fetch recent history first for release comparisons

### Fixed
- keep setup logs off structured stdout

## [0.580.17] - 2027-01-02

### Changed
- pack a repository's history once per base, not for every gate checkout

## [0.580.16] - 2027-01-02

### Changed
- reuse installs of pnpm workspaces between gates and Cooks
- ask GitHub for each fact once while publishing

## [0.580.15] - 2027-01-02

### Changed
- ask for a checkout's fixed facts once per operation

### Fixed
- reuse prepared gate extension pins
- give a loaded host time to finish exec

## [0.580.14] - 2027-01-02

### Changed
- ask for a checkout's fixed facts once per operation

## [0.580.13] - 2027-01-02

### Changed
- look for a run's leftover processes only when it ends
- keep the shared SSH connection to a runner open

### Fixed
- name the calling agent in PR disclosures

## [0.580.12] - 2027-01-02

### Changed
- keep the shared SSH connection to a runner open
- start isolated commands without forking Homeboy

### Fixed
- name the calling agent in PR disclosures

## [0.580.11] - 2027-01-02

### Changed
- start isolated commands without forking Homeboy
- leave debug information out of dev and test builds

## [0.580.10] - 2027-01-02

### Changed
- leave debug information out of dev and test builds
- batch extension release checks and overlap runner acquisition

### Fixed
- retry scope discovery during Linux exec

## [0.580.9] - 2027-01-02

### Changed
- batch extension release checks and overlap runner acquisition

### Fixed
- retry scope discovery during Linux exec

## [0.580.8] - 2027-01-02

### Fixed
- don't stop a gate for an extension it doesn't use

## [0.580.7] - 2027-01-02

### Fixed
- don't stop a gate for an extension it doesn't use

## [0.580.6] - 2027-01-02

### Fixed
- prioritize repair after repeated gate environment failures

## [0.580.5] - 2027-01-02

### Fixed
- prioritize repair after repeated gate environment failures

## [0.580.4] - 2027-01-01

### Fixed
- read a release range without downloading the repository's files

## [0.580.3] - 2027-01-01

### Fixed
- reuse installed extensions when pinned content matches

## [0.580.2] - 2027-01-01

### Fixed
- run the other gates when only lint rejects a candidate

## [0.580.1] - 2027-01-01

### Fixed
- suggest a regate where the Cook's gates ran

## [0.580.0] - 2027-01-01

### Added
- expose review, upgrade, and ship timings in run hotspots

## [0.579.7] - 2027-01-01

### Changed
- notice the end of a short Lab job without a 5 s wait

## [0.579.6] - 2027-01-01

### Fixed
- read shared assets through a gate's linked store

## [0.579.5] - 2027-01-01

### Fixed
- never replace an installed extension with an older one on upgrade

## [0.579.4] - 2027-01-01

### Fixed
- run a package's tests when its in-repo dependency changed

## [0.579.3] - 2027-01-01

### Fixed
- build gates from the manifest at the Cook's base commit

## [0.579.2] - 2026-12-31

### Changed
- let a root gate say which packages it already tests

## [0.579.1] - 2026-12-31

### Changed
- check gate tools on the Lab without copying the project

## [0.579.0] - 2026-12-31

### Added
- deliver run outcomes to the session that started them

## [0.578.0] - 2026-12-31

### Added
- deliver run outcomes to the session that started them

## [0.577.0] - 2026-12-31

### Added
- apply formatting fixes instead of failing the attempt

### Fixed
- settle a Cook's record when its recoverable candidate is published

## [0.576.0] - 2026-12-31

### Added
- apply formatting fixes instead of failing the attempt

### Fixed
- settle a Cook's record when its recoverable candidate is published

## [0.575.37] - 2026-12-31

### Changed
- give review test the host paths its extension declares

## [0.575.36] - 2026-12-31

### Changed
- reuse the PHPUnit file list instead of booting WordPress for it

## [0.575.35] - 2026-12-31

### Fixed
- trim stale Cargo incremental state in pooled slots

## [0.575.34] - 2026-12-31

### Changed
- keep the version out of the crate everything depends on

### Fixed
- say what happened when a repro passes on base

## [0.575.33] - 2026-12-31

### Changed
- keep the version out of the crate everything depends on

## [0.575.32] - 2026-12-31

### Changed
- keep the build cache valid after a failed gate

### Fixed
- put dependency download stores under the shared cache limit

## [0.575.31] - 2026-12-31

### Fixed
- put dependency download stores under the shared cache limit

## [0.575.30] - 2026-12-31

### Changed
- keep Git provenance out of the product identity crate

## [0.575.29] - 2026-12-30

### Fixed
- keep runner exec jobs from starving Cooks and gates

## [0.575.28] - 2026-12-30

### Fixed
- run the base repro alongside the first agent attempt

## [0.575.27] - 2026-12-30

### Fixed
- keep shared gate caches out of the failed-run budget

## [0.575.26] - 2026-12-30

### Changed
- give extension installs the adapter's shared download cache

## [0.575.25] - 2026-12-30

### Changed
- give extension installs the adapter's shared download cache

## [0.575.24] - 2026-12-30

### Fixed
- reuse stable source paths for Cargo gates
- keep the generated lint gate when gates are replaced

## [0.575.23] - 2026-12-30

### Fixed
- reconcile version-only conflicts after overlapping releases

## [0.575.22] - 2026-12-30

### Fixed
- preserve component attribution on gate-fix attempts

## [0.575.21] - 2026-12-30

### Fixed
- split dependency setup time in the gate receipt

## [0.575.20] - 2026-12-30

### Changed
- keep the setup cache of one component between gates

### Fixed
- record a cancel during agent work as cancelled, not failed

## [0.575.19] - 2026-12-30

### Changed
- reap SSH workspaces in two connections

### Fixed
- reuse runner identity reads within each startup phase
- time every part of the source copy before an agent attempt

## [0.575.18] - 2026-12-30

### Changed
- reap SSH workspaces in two connections

### Fixed
- time every part of the source copy before an agent attempt

## [0.575.17] - 2026-12-30

### Fixed
- merge again when the base moved during the merge

## [0.575.16] - 2026-12-30

### Changed
- check origin refs in one process and find repository roots without Git

### Fixed
- resolve launch destination and transfer cost once

## [0.575.15] - 2026-12-30

### Fixed
- resolve launch destination and transfer cost once

## [0.575.14] - 2026-12-30

### Fixed
- time the startup step before cook.execution

## [0.575.13] - 2026-12-30

### Fixed
- resolve worktree paths without per-registration Git probes
- deliver steers to attempts dispatched through deferred staging
- preserve Cook component and mission on later attempts

## [0.575.12] - 2026-12-30

### Fixed
- deliver steers to attempts dispatched through deferred staging
- preserve Cook component and mission on later attempts

## [0.575.11] - 2026-12-30

### Fixed
- preserve Cook component and mission on later attempts

## [0.575.10] - 2026-12-30

### Fixed
- keep the shared gate setup when an extension updates mid-Cook

## [0.575.9] - 2026-12-29

### Fixed
- refresh Composer root metadata after restoring vendor
- publish archives from beside the dist manifest
- protect existing pull requests from incomplete candidates

## [0.575.8] - 2026-12-29

### Fixed
- protect existing pull requests from incomplete candidates

## [0.575.7] - 2026-12-29

### Fixed
- don't reinstall dependencies the gate setup already prepared
- keep an explicit Refs from the Cook prompt
- build platform binaries while quality gates run

## [0.575.6] - 2026-12-29

### Fixed
- keep an explicit Refs from the Cook prompt
- build platform binaries while quality gates run

## [0.575.5] - 2026-12-29

### Fixed
- build platform binaries while quality gates run

## [0.575.4] - 2026-12-29

### Fixed
- count workflow CPU once
- resolve gate dependency folders once and send gate inputs over one connection

## [0.575.3] - 2026-12-29

### Fixed
- let gates share setup with the lint gate when the base is the same
- continue the original task after a provider interruption

## [0.575.2] - 2026-12-29

### Fixed
- look up finalized artifacts by digest

## [0.575.1] - 2026-12-29

### Fixed
- send the failing output in CI repair feedback
- sweep provider evidence with gate inputs
- publish gate-green incomplete candidates with --publish-incomplete-draft

## [0.575.0] - 2026-12-29

### Added
- release a tested commit while the default branch moves

## [0.574.16] - 2026-12-29

### Fixed
- reclaim executor artifacts and candidate bundles
- reclaim orphaned workload scratch after one day
- reject shared gate setup after an overwrite

## [0.574.15] - 2026-12-29

### Fixed
- share setup across gates in one Cook attempt

## [0.574.14] - 2026-12-29

### Fixed
- give runtime tmp maintenance its share of the daemon pass
- stop spawning ps during normal macOS supervision

## [0.574.13] - 2026-12-29

### Fixed
- defer base test runs until candidate comparison needs them

## [0.574.12] - 2026-12-29

### Changed
- share one tree remover

### Fixed
- leave clean moved-target replays to PR checks by default

## [0.574.11] - 2026-12-28

### Fixed
- set up the hermetic test environment in one process

## [0.574.10] - 2026-12-28

### Fixed
- remove child folders after the last record is released
- reclaim recovered attempts after their source checkout is gone

## [0.574.9] - 2026-12-28

### Fixed
- keep HOME changes from rebuilding tests
- resume bounded runtime-tmp reclamation

## [0.574.8] - 2026-12-28

### Fixed
- allow clean merges with documentation-only overlap
- preserve warm Cargo targets when single-use runs finish
- stop publication when operator feedback is pending

## [0.574.7] - 2026-12-28

### Fixed
- promote unpublished feedback on the original base
- report artifact-less attachments and discarded deploy settings

## [0.574.6] - 2026-12-28

### Fixed
- publish Homebrew formulas without downgrading the tap
- share Composer downloads across isolated gates
- resolve prefixed GitHub releases and honor Git commit markers
- surface review lint passes in runs hotspots

## [0.574.5] - 2026-12-28

### Fixed
- keep gate phase names stable across Cook bases

## [0.574.4] - 2026-12-28

### Fixed
- skip Git base lint when the candidate is clean

## [0.574.3] - 2026-12-28

### Fixed
- report why a typed upgrade failure was refused

## [0.574.2] - 2026-12-28

### Fixed
- report the runner's own reason when preflight stops an upgrade
- update the source checkout before recording its revision
- skip daemon startup when a managed peer serves the store

## [0.574.1] - 2026-12-28

### Fixed
- report attempt failures before promotion
- report unreadable runner inventory as an unknown transfer
- release the shared size record before walking roots

## [0.574.0] - 2026-12-28

### Added
- add package-only exact-ref previews

### Fixed
- let doctor find the runner daemon's store

## [0.573.1] - 2026-12-28

### Fixed
- keep the stall timeout and resource guard after a daemon restart

## [0.573.0] - 2026-12-28

### Added
- let a gate name tests the change will add

## [0.572.2] - 2026-12-28

### Fixed
- report Lab gate progress before runner submission
- keep reporting progress after daemon restart

## [0.572.1] - 2026-12-28

### Fixed
- explain refused base test checks and reserve baseline_red for proven failures

## [0.572.0] - 2026-12-28

### Added
- run lint gates before tests and report all lint findings together
- let self-pinning themes opt in to the release layout

### Fixed
- release only after published Homeboy can read the manifest

## [0.571.3] - 2026-12-28

### Fixed
- treat extension update as maintenance of this host
- defer a category whose lock another cleanup holds
- refresh extensions with the newly installed controller

## [0.571.2] - 2026-12-28

### Fixed
- keep multiline feedback from blocking verified publication
- resume every category where the last automatic pass stopped

## [0.571.1] - 2026-12-28

### Fixed
- expire unused gate inputs

## [0.571.0] - 2026-12-28

### Added
- let a release layout require a component setting

## [0.570.17] - 2026-12-28

### Fixed
- record a cancelled continuation as cancelled, not failed
- reuse a recent process listing across scratch deletions

## [0.570.16] - 2026-12-28

### Fixed
- remove an invocation's temp tree when it ends
- wait for unlisted required checks

## [0.570.15] - 2026-12-27

### Fixed
- gates wait while the runner daemon is unverified

## [0.570.14] - 2026-12-27

### Fixed
- give admitted dependency trees time to reclaim storage

## [0.570.13] - 2026-12-27

### Fixed
- report when a Git command is terminated by a signal
- preserve managed service stop requests across heartbeats
- use the newest upstream root when retrying a continued PR

## [0.570.12] - 2026-12-27

### Fixed
- recognize local step binding after materialization
- report kernel memory kills on interrupted attempts
- finish interrupted Cook baseline removals

## [0.570.11] - 2026-12-27

### Fixed
- let retries publish to their Cook’s destination after transport replacement
- stop retrying repairs for superseded PR heads
- refresh the destination index before publication reset

## [0.570.10] - 2026-12-27

### Fixed
- reclaim whole scratch leases before scanning dependency trees

## [0.570.9] - 2026-12-27

### Fixed
- prepare gate fixes on the candidate's recorded base
- support direct installs on WordPress Studio

## [0.570.8] - 2026-12-27

### Fixed
- attribute attempt time to the phase that ran

## [0.570.7] - 2026-12-27

### Fixed
- follow the queued target repair instead of starting a second one

## [0.570.6] - 2026-12-27

### Fixed
- skip vanished temp entries and report retention failure causes
- project the current Cook attempt in list
- connect local clients to the service daemon on their store

## [0.570.5] - 2026-12-27

### Fixed
- return feedback when its attempt ends unpublished

## [0.570.4] - 2026-12-27

### Fixed
- queue target repairs on delivery blockers
- stop rescanning retained run artifacts

## [0.570.3] - 2026-12-27

### Fixed
- a base that could not be measured is not reported as red
- publish only artifacts built from the tagged commit

## [0.570.2] - 2026-12-27

### Fixed
- reclaim dependency trees from idle finished attempts
- continue publication when upstream configuration fails

## [0.570.1] - 2026-12-27

### Fixed
- wait through brief runner outages during Cook admission

## [0.570.0] - 2026-12-27

### Added
- add --moved-target to leave a moved target to PR checks

### Changed
- remove readers for unwritten orchestration values

### Fixed
- report verified blocked Cooks as agent declines
- reconcile pruned Lab jobs from durable run records
- reclaim finished Lab workspaces from any controller on the runner that holds them

## [0.569.3] - 2026-12-27

### Fixed
- make diagnose report the Cook's recorded stop reason

## [0.569.2] - 2026-12-27

### Changed
- make a job store transaction cost only the jobs it changes

### Fixed
- allow persisted release notes of any component in the repository

## [0.569.1] - 2026-12-25

### Fixed
- a gate that timed out on a busy Lab is retried with a larger limit

## [0.569.0] - 2026-12-25

### Added
- log a daily storage line with recorded category sizes

### Changed
- finish interrupted runner execs from one daemon pass

### Fixed
- keep runs with referenced command arguments writable

## [0.568.2] - 2026-12-25

### Fixed
- report CPU by thread group in the usage line

## [0.568.1] - 2026-12-25

### Fixed
- retry a continued pull request after its agent merged the target branch

## [0.568.0] - 2026-12-25

### Added
- add --withhold-gate-output to keep gate output off the forge

## [0.567.3] - 2026-12-25

### Changed
- delete refusals no stored run can trigger

### Fixed
- retry a tagged release that never got a build runner

## [0.567.2] - 2026-12-25

### Changed
- remove the finished run-record conversions

## [0.567.1] - 2026-12-25

### Changed
- answer task history from run rows over one store connection

## [0.567.0] - 2026-12-25

### Added
- announce when a cadence starts failing and when it recovers

### Changed
- delete the last public items only tests call

## [0.566.8] - 2026-12-25

### Changed
- delete public items only tests call

### Fixed
- a foreach step never finishes before its last item

## [0.566.7] - 2026-12-25

### Changed
- delete 60 public items nothing calls

### Fixed
- recover opens the pull request after a failed publication pushed the branch

## [0.566.6] - 2026-12-24

### Changed
- resolve the component once per gate environment

### Fixed
- give step children the state directory of the daemon that spawned them

## [0.566.5] - 2026-12-24

### Changed
- take the run resource's state and phase from the run projection

### Fixed
- end a cancelled step's runner wait promptly; merge service tests
- no needs-attention alert for an attempt that has a successor
- log the daemon's own resource use and slow requests

## [0.566.4] - 2026-12-24

### Changed
- decide ownership and recovery from one run projection
- drop handoff re-checks the store already makes

## [0.566.3] - 2026-12-24

### Changed
- give every private run-record field a sealed row

## [0.566.2] - 2026-12-24

### Changed
- seal the remaining run-record fields

## [0.566.1] - 2026-12-24

### Fixed
- drop triggers this version does not declare

## [0.566.0] - 2026-12-24

### Added
- let a gate declare its failure final

### Changed
- run metadata accepts only a closed set of annotations

### Fixed
- do not re-run the gates of a red candidate on a moved target

## [0.565.37] - 2026-12-24

### Changed
- controller failure and staging ownership as typed fields

## [0.565.36] - 2026-12-24

### Changed
- provider executions as a typed ledger

## [0.565.35] - 2026-12-24

### Fixed
- count a timed-out provider execution once

## [0.565.34] - 2026-12-24

### Fixed
- let an agent declare that no change is needed

## [0.565.33] - 2026-12-24

### Fixed
- stop one job's processes from holding every gate

## [0.565.32] - 2026-12-24

### Changed
- progress and workspace evidence as typed fields

## [0.565.31] - 2026-12-24

### Changed
- reuse just-fetched tags when planning a release

### Fixed
- give local agents and gates their own admission slots

## [0.565.30] - 2026-12-24

### Changed
- materialization evidence as typed fields
- check only a run's own leases when removing scratch

## [0.565.29] - 2026-12-24

### Fixed
- count deleted and renamed files when choosing tests

## [0.565.28] - 2026-12-23

### Changed
- stop refetching full history for partial-clone bundles

## [0.565.27] - 2026-12-23

### Changed
- provider execution state as one typed field

### Fixed
- run the full suite when a changed file may affect tests

## [0.565.26] - 2026-12-23

### Changed
- terminal failure and stale-run evidence as typed fields

### Fixed
- tell agents how to wait for background work
- report a detached Cook as launched when its step starts first

## [0.565.25] - 2026-12-23

### Fixed
- stop the hermetic runner script racing other tests

## [0.565.24] - 2026-12-23

### Changed
- candidate adoption and acceptance as typed fields

## [0.565.23] - 2026-12-23

### Changed
- delivery and publication state as typed fields
- deliver finished steps without waiting for the next poll

## [0.565.22] - 2026-12-23

### Changed
- optimize SQLite, clap and serde_json in dev builds

### Fixed
- run the full suite when a build manifest changes

## [0.565.21] - 2026-12-23

### Fixed
- skip a needless process scan and make the steer test wait for its provider
- settle a Cook whose pull request already merged or closed without an alert

## [0.565.20] - 2026-12-23

### Fixed
- keep waiting through a GitHub connection failure
- keep submission identity on runs recorded before it became typed

## [0.565.19] - 2026-12-23

### Changed
- notice a finished provider without waiting out the poll interval
- delete the reverse-broker job claim fields

### Fixed
- keep a Cook cancelled during launch cancelled
- wait for a head's workflow runs to finish, not only its listed checks

## [0.565.18] - 2026-12-23

### Fixed
- show the tool call in flight and tell agents to search only their workspace
- keep Cook identity on runs recorded before it became a typed field

## [0.565.17] - 2026-12-23

### Fixed
- repair a check that still fails after one base update

## [0.565.16] - 2026-12-23

### Changed
- notice a finished command without waiting out the poll interval
- delete uncalled runner and contract code

### Fixed
- follow payload references in every run record reader

## [0.565.15] - 2026-12-23

### Changed
- delete uncalled worktree and cleanup code

## [0.565.14] - 2026-12-23

### Changed
- start the next step as soon as a step ends

### Fixed
- replace a macOS daemon that lost its login session
- keep Latest on the highest version

## [0.565.13] - 2026-12-23

### Changed
- repository, controller and fanout identity as typed fields
- start the next ordered child as soon as a merge is confirmed

### Fixed
- stop a finished preview phase waiting for its heartbeat

## [0.565.12] - 2026-12-23

### Fixed
- keep step start and finish times after job compaction
- confirm a timed-out agent's diff before publishing it
- ignore the primary checkout's untracked files at Cook admission

## [0.565.11] - 2026-12-23

### Changed
- delete the unused reserved-CPU gate lane

## [0.565.10] - 2026-12-23

### Changed
- Cook identity as typed run fields
- run every SSH runner as a host service

## [0.565.9] - 2026-12-23

### Changed
- stop adopting controller jobs without a scope

### Fixed
- kill a descendant adopted after the kill deadline
- stop rewriting the lease file on every request
- size unseen gates by measured demand and honor priority
- keep the destination worktree consistent when a Cook publishes its branch
- settle gate runs that have no daemon job

## [0.565.8] - 2026-12-22

### Fixed
- skip the service restart when the daemon already runs the selected binary

## [0.565.7] - 2026-12-22

### Changed
- pack the dependency cache with zstd
- settle runs whose runner job has ended

### Fixed
- stop without waiting for an unanswered health probe

## [0.565.6] - 2026-12-22

### Changed
- make progress saves cheap and skip unchanged ones
- drop recovery for old Lab Git label refusals

### Fixed
- give cancelled workloads their full shutdown grace
- let a starting step finish launching before the daemon stops

## [0.565.5] - 2026-12-22

### Changed
- drop redundant checks from the reconcile sweep

### Fixed
- run the full suite when the test harness changes

## [0.565.4] - 2026-12-22

### Changed
- drop test-only disconnect parameters and generation selection
- recover one runner-exec source per child
- remove run-dir recovery from observation reconcile
- retry lineage as typed fields

### Fixed
- use synchronous=NORMAL on every observation store connection
- settle task worktree records when their run ends

## [0.565.3] - 2026-12-22

### Changed
- index the stale-job and workflow-child lookups

### Fixed
- stop the test wrapper hiding crashes and lost output, and leaking temp directories

## [0.565.2] - 2026-12-22

### Fixed
- hold Lab Cooks for their --after prerequisites
- recover the finished candidate of an attempt from a retired layout

## [0.565.1] - 2026-12-22

### Fixed
- judge each check by its latest run

## [0.565.0] - 2026-12-22

### Added
- make one release commit for a components: all run

### Fixed
- stop the dependency cache evicting itself on every monorepo run
- reclaim runtime-tmp and controller-scratch with zero free inodes
- let an operator retire feedback a green candidate already satisfies

## [0.564.0] - 2026-12-22

### Added
- reclaim dependency trees from finished controller-scratch workspaces and shorten retention under pressure

### Changed
- runner phase projection as a typed field

### Fixed
- keep isolated gate temp on disk and report storage failures honestly
- run cleanup on the host whose worktrees it cleans

## [0.563.2] - 2026-12-22

### Changed
- prepared base and gate baselines as typed fields

### Fixed
- let recover reach its step on hosts that deny local placement
- send failing tests to the next attempt despite an earlier setup error

## [0.563.1] - 2026-12-22

### Fixed
- keep a re-adopted job's result when its child exits
- release terminal runs whose pull request merged or closed

## [0.563.0] - 2026-12-22

### Added
- validate launches and return the run ID before admission

### Fixed
- let CI finish before updating a head that is behind its base
- stop pre-upgrade processes from restarting the upgraded daemon

## [0.562.3] - 2026-12-22

### Fixed
- read runner job and remote run IDs from their typed run fields
- drop converged controller-scratch rows from the index
- report an accepted cancel that is still settling
- fail when an analyzer cannot start and show why
- keep a step alive until its process group ends
- read failing tests past error: lines printed by passing tests

## [0.562.2] - 2026-12-22

### Changed
- Cook workspace binding as typed fields
- count replacement blockers from run states without loading results
- fold placement and admission leftovers into typed fields
- delete retired compatibility paths and the tests that guard them

### Fixed
- keep a partial delivery's remaining scope on its source issue
- say Closes when the agent completed the task, even without a repro
- recover active jobs of a dead daemon scope on a shared store
- honor ordered .buildignore includes in packages

## [0.562.1] - 2026-12-22

### Changed
- drop runner-binding metadata copies in favour of lab_handoff, runner_job_terminal and run_owners
- execution scheduling and step failure state as typed fields
- release recorded Cook reservations without loading payloads

### Fixed
- accept a v-prefixed --version
- adopt a candidate from its clean base and name paths blocking adoption

## [0.562.0] - 2026-12-22

### Added
- add `runs find` to resolve PR, SHA, branch and id handles to persisted runs

### Fixed
- stop inheriting workload-scoped TMPDIR into spawned daemons
- exclude dependency hydration writes from Lab candidates
- derive Cook worktrees from registered primary checkouts
- reject bases missing from origin before admission
- only open PRs or pushed branches block a Cook destination

## [0.561.6] - 2026-12-21

### Changed
- delete drain intake and state.drain now that upgrades restart and re-adopt

### Fixed
- reclaim Lab workspaces on the host that materialized them, reporting owner and inodes
- keep gate logs and continuation workers off reclaimed temp roots

## [0.561.5] - 2026-12-21

### Fixed
- publish cumulative changes after remediation
- expire passed runs and their artifacts after seven days

## [0.561.4] - 2026-12-21

### Fixed
- page Cook list, resolve Cook IDs across placements, always print the ID on --detach
- typed newer-store error, schema-aware upgrade guard, and runner doctor schema check

## [0.561.3] - 2026-12-21

### Fixed
- separate Cook gate queue time from command runtime
- rearm a failed unclaimed continuation whose candidate passed its gates
- gate pre-existing base test failures as a delta instead of aborting baseline_red

## [0.561.2] - 2026-12-21

### Fixed
- report live Cook publication as queued or in progress, not unattempted
- cap local execution and explain admission holds

## [0.561.1] - 2026-12-21

### Fixed
- tolerate unknown child start identities in the job ledger

## [0.561.0] - 2026-12-21

### Added
- enforce per-job CPU grants on Lab

### Fixed
- recover Cook candidates that conflict with a moved target

## [0.560.5] - 2026-12-21

### Changed
- promotion progress and replacement-gate fences as typed fields

### Fixed
- upgrade restarts and re-adopts work instead of draining until idle
- explain controller-behind admission waits

## [0.560.4] - 2026-12-21

### Fixed
- reclaim idle shared Cargo targets without lifecycle metadata
- verify Lab Git materialization modes at harvest
- deduplicate control-plane ledger payloads

## [0.560.3] - 2026-12-21

### Changed
- remove base gates; verify ordinary gates only on the candidate

## [0.560.2] - 2026-12-21

### Changed
- hydrate only changed components in Lab review loops
- compress dependency cache publications without reflinks

### Fixed
- account for inode pressure and resume scratch retention
- share npm downloads across isolated gate homes
- exclude reaped job writes from daemon pressure attribution

## [0.560.1] - 2026-12-21

### Fixed
- let queued jobs survive refresh restarts
- mirror agent-task artifact refs before terminal registration

## [0.560.0] - 2026-12-21

### Added
- fetch staged source directly from origin
- land published PRs with --ship

### Changed
- store cancel request and live-cancel custody as one typed field
- use Git trees for exec patch capture
- reuse immutable Cargo cache files
- plan dependency setup without running providers

### Fixed
- avoid scanning protected job payloads during retention
- bound controller scratch sizing and resume retention
- stop SSH workspace prune from mistaking its wrapper for an owner
- make cook-batch plan-only results explicit

## [0.559.3] - 2026-12-20

### Fixed
- eliminate the gate containment test PID race

## [0.559.2] - 2026-12-20

### Changed
- skip changed-since-base gates during Cook base-gate admission
- one restart-survival verdict from the daemon job ledger
- stop scanning settled history during idle maintenance

## [0.559.1] - 2026-12-20

### Fixed
- name the gate CPU reserve when it holds Lab admission
- Restore recovery when moved-target verification is blocked

## [0.559.0] - 2026-12-20

### Added
- replay retained runner results during Cook recovery

### Fixed
- re-adopt local children by portable process start identity

## [0.558.9] - 2026-12-20

### Fixed
- bound rendered gate names and label changed-component gates

## [0.558.8] - 2026-12-20

### Fixed
- stage release batches before switching providers first
- record step timeout kills as timed_out

## [0.558.7] - 2026-12-20

### Fixed
- reclaim job temporary files with scratch leases

## [0.558.6] - 2026-12-20

### Fixed
- wait for gate scratch space and retry storage failures
- recover candidates after Lab gate transport failures
- honor host placement policy during regate recovery
- isolate hygiene, runtime promotion, and release fixtures

## [0.558.5] - 2026-12-20

### Changed
- skip terminal history scans when no jobs are due

### Fixed
- attribute Cook usage to recorded phases

## [0.558.4] - 2026-12-19

### Fixed
- scope breaking commits to the monorepo component they name
- preserve the start of timed-out gate logs

## [0.558.3] - 2026-12-19

### Fixed
- never orphan a task Cook admission whose launcher dies before recording it

## [0.558.2] - 2026-12-19

### Fixed
- bind Lab gate candidate check to HEAD and tree, and let adoption supersede a stale regate failure

## [0.558.1] - 2026-12-19

### Changed
- run same-runner Lab gates in the verified agent-stage workspace

### Fixed
- keep run-plan envelopes parseable through runner result redaction

## [0.558.0] - 2026-12-19

### Added
- add per-gate must-pass verification

## [0.557.2] - 2026-12-18

### Fixed
- type unpublished ship repair retries instead of polling CI on their local SHA
- admit red test baselines with identified failures

## [0.557.1] - 2026-12-18

### Fixed
- create issue Cook destinations at the pinned base

## [0.557.0] - 2026-12-18

### Added
- make the caller-data size limit configurable

## [0.556.0] - 2026-12-18

### Added
- stop retrying repeated step failures

## [0.555.1] - 2026-12-17

### Changed
- seed a persistent runner Git mirror for thin transfers and record materialization retries

## [0.555.0] - 2026-12-17

### Added
- Show live provider activity and make run logs easier to page

### Fixed
- verify local delivery after Cook conflict recovery

## [0.554.24] - 2026-12-17

### Fixed
- converge runner binaries by kind

## [0.554.23] - 2026-12-17

### Fixed
- adopt gate receipts after runner reconnect

## [0.554.22] - 2026-12-17

### Fixed
- keep nested bullets as entry details

## [0.554.21] - 2026-12-16

### Fixed
- recover Cooks whose controller daemon stopped with the job active
- accept object-cache checkouts when snapshots exclude .git
- keep the cause, log ref, and workspace of a failed gate dependency setup
- one controller/daemon skew verdict that names a converging fix
- never replace a compatible daemon with work in flight because a client of another build connected
- print the JSON status envelope with wait_reason when piped
- replay npm prepare after a dependency cache restore
- keep dev-sync builds and name failed runner commands
- name the missing destination plainly when --head and --task-url are absent

## [0.554.20] - 2026-12-16

### Fixed
- reconnect and adopt terminal receipts for in-flight jobs
- retry transient Git transport failures during Cook admission

## [0.554.19] - 2026-12-16

### Fixed
- verify warm-cache checkouts as Git materializations

## [0.554.18] - 2026-12-16

### Fixed
- converge when the live file already matches the merged commit
- isolate missing release assets in outdated deploys

## [0.554.17] - 2026-12-15

### Fixed
- pin PR rework to the advertised merge-base

## [0.554.16] - 2026-12-15

### Fixed
- retain failed step and Cook gate output

## [0.554.15] - 2026-12-15

### Fixed
- show live Lab baseline gate preparation in status

## [0.554.14] - 2026-12-15

### Fixed
- estimate Lab Git transfer cost before placement
- cascade Cook cancellation to active attempts and report what stopped
- bind gate fixtures in provider sessions

## [0.554.13] - 2026-12-15

### Fixed
- give gate setup its own timeout budget

## [0.554.12] - 2026-12-14

### Fixed
- compact gate Git caches and pack only pinned history
- seed missing gate commits from origin on the runner
- reuse frozen provider evidence after concurrent publish

## [0.554.11] - 2026-12-14

### Fixed
- deliver feedback after terminal attempts

## [0.554.10] - 2026-12-14

### Fixed
- wait for rebound Cook attempts to publish

## [0.554.9] - 2026-12-14

### Fixed
- treat failing repro gates as candidate failures

## [0.554.8] - 2026-12-13

### Fixed
- route scoped review and review batch to Lab

## [0.554.7] - 2026-12-13

### Fixed
- align staged workspace root and dispatch cwd for nested components

## [0.554.6] - 2026-12-13

### Fixed
- derive continuation deadlines from declared budgets

## [0.554.5] - 2026-12-12

### Fixed
- rebuild missing published continuation workspaces

## [0.554.4] - 2026-12-12

### Fixed
- surface feedback continuation refusals

## [0.554.3] - 2026-12-12

### Fixed
- acknowledge feedback continuation intents

## [0.554.2] - 2026-12-12

### Fixed
- show dependency setup commands and working directories in preview
- repair legacy target-move blockers on the live tip
- name the failing gate command and first error line in notifications

## [0.554.1] - 2026-12-12

### Fixed
- give repairs check evidence, key them per failure, and block on a dead continuation

## [0.554.0] - 2026-12-12

### Added
- include upstream changes in dependency refresh notes

### Fixed
- Follow replacement Lab gate jobs without re-enqueueing

## [0.553.0] - 2026-12-12

### Added
- add --publish ready so green Cooks mark their PR ready on the current head
- one-line status, plain capacity blockers, list limit, raw runner exec

### Fixed
- warn on Cook status only for incompatible runner version skew
- give dependency_hydration_failed real recovery actions in diagnose
- carry runner package-manager download caches into the gate command
- runner object cache, output cache roots, PR body preservation
- report the running timeline phase and its elapsed time in status, not a stale provider_start
- run base gates before workspace/agent work; add --preview --run-base-gates
- install composer path-repository members from the owning root and honor --skip-deps-hydration in Cook gates

## [0.552.1] - 2026-12-12

### Fixed
- read missing release changelogs from the deployed tag
- show diagnose as plain text on a terminal

## [0.552.0] - 2026-12-12

### Added
- recover repairs a target-move conflict or red re-verification instead of looping on publish

### Fixed
- derive component test deadlines from the gate budget

## [0.551.1] - 2026-12-12

### Fixed
- match repro gates with the bound base SHA

## [0.551.0] - 2026-12-11

### Added
- wait for --after prerequisites before a Cook starts

## [0.550.0] - 2026-12-11

### Added
- pin mixed external and monorepo releases in one set

## [0.549.0] - 2026-12-11

### Added
- add host-owned command strategy

### Fixed
- rebind landing after a Cook repair

## [0.548.1] - 2026-12-11

### Changed
- one reconcile_with_target decides what a moved publication target means

### Fixed
- export current packages in release previews

## [0.548.0] - 2026-12-11

### Added
- pin a checkout-less bulk deploy to a planned release set
- deploy report command with webhook embed notification transport

## [0.547.1] - 2026-12-11

### Changed
- one replay_onto replaces hand-rolled merge-tree calls

## [0.547.0] - 2026-12-11

### Added
- steer a queued or running Cook without cancelling it
- deploy monorepo components from their own prefixed release assets

### Fixed
- machine-readable skip reasons and failing exit for misconfigured or all-skipped deploys
- repair main build after #20541 + #20513 (validate_reviewer_visible_gates signature)

## [0.546.2] - 2026-12-11

### Fixed
- replace a Cook's gate on regate and cook-feedback, name tracked-file gate mutations
- validate Cook admission synchronously with precise errors
- operator can publish a gate_failed Cook with recorded override evidence

## [0.546.1] - 2026-12-11

### Fixed
- decide the publication target from recorded publication state and refuse when the PR head cannot be observed
- do not treat the pushed publication branch as upstream in the delta-equivalence check
- report baseline_red stops with the red gate and base in status, diagnose and workflow items

## [0.546.0] - 2026-12-11

### Added
- move a queued gate off a saturated runner with recover --regate --placement

## [0.545.1] - 2026-12-11

### Fixed
- read gate-tree validation dependencies from the manifest, not as the manifest
- truncate the WAL after compact-store's VACUUM

## [0.545.0] - 2026-12-11

### Added
- name the binding Lab admission hold in capacity and status

## [0.544.8] - 2026-12-11

### Changed
- reuse the materialized base for Lab gates

### Fixed
- skip reverification when the target delta is disjoint and show it in status

## [0.544.7] - 2026-12-11

### Fixed
- serialize task-URL Cook admission with durable slice reservations

## [0.544.6] - 2026-12-11

### Changed
- store pre-execution runner status and finalization gate evidence once

### Fixed
- bound declared-base Git fetch by a stall deadline, not a wall clock
- classify artifact list entries and keep gate logs as showable artifacts
- make cook --preview a usable dry run

## [0.544.5] - 2026-12-11

### Changed
- drop dead runner events and reclaim store space

### Fixed
- group Cook alerts by workflow pass and blocker

## [0.544.4] - 2026-12-11

### Fixed
- explain runner refusals with placement and readiness evidence
- keep missing artifact media types from blocking Cook handoffs

## [0.544.3] - 2026-12-11

### Fixed
- show meaningful failed gate output in status and diagnose
- pause on environment failures without spending another attempt

## [0.544.2] - 2026-12-11

### Fixed
- show Lab version skew and preserve source installs
- make admission stop reasons actionable

## [0.544.1] - 2026-12-11

### Changed
- rewrite legacy run payloads once and drop their fallbacks

### Fixed
- surface actionable health verdicts in doctor and status

## [0.544.0] - 2026-12-11

### Changed
- report consistent placement and configured Lab capacity
- show compact workflow progress and bound JSON inputs

### Fixed
- offload heavy auto gates when the controller is under pressure
- stop retrying exhausted Lab admission waits

## [0.543.1] - 2026-12-11

### Fixed
- store runner evidence previews by content hash
- derive distinct heads for concurrent Cooks

## [0.543.0] - 2026-12-11

### Added
- report controller and daemon version skew

### Changed
- store finalization proof once per Cook attempt

## [0.542.3] - 2026-12-11

### Fixed
- align Cook placement with Lab handoff
- bound runner terminal output in attempt records

## [0.542.2] - 2026-12-10

### Fixed
- read checkout-less changelogs from release artifacts

## [0.542.1] - 2026-12-10

### Changed
- store a bounded runner-job terminal projection instead of the full event log

## [0.542.0] - 2026-12-10

### Added
- label Cook gates and list each gate under its label

## [0.541.2] - 2026-12-10

### Fixed
- run a review-only continuation when a green Cook's session ends before review
- forward the Homeboy config root into Cook provider shells

## [0.541.1] - 2026-12-10

### Fixed
- identical Cook relaunch follows the in-flight Cook; --detach prints its status command

## [0.541.0] - 2026-12-10

### Added
- end cook-batch as recoverable, not failed, with one summary notification

### Changed
- read each run record once per Cook recovery plan

### Fixed
- diagnose shows one line per failed gate and carries the gate command once
- resolve printed artifact URIs, summarize the real dependency error, retry network setup failures

## [0.540.0] - 2026-12-10

### Added
- report previous_version and shipped changelog entries on deploy results

### Fixed
- never pass review test when zero commands execute

## [0.539.0] - 2026-12-10

### Added
- rework stacked PRs on their own base and check gates on base
- support --detach on recover for long-running regates

## [0.538.8] - 2026-12-10

### Changed
- build the Cook recovery plan once per status call

## [0.538.7] - 2026-12-09

### Fixed
- require conventional PR titles for components whose CI runs the release

## [0.538.6] - 2026-12-09

### Fixed
- wait for Lab runner eligibility instead of failing controller-owned Cook attempts as invalid_input

## [0.538.5] - 2026-12-09

### Fixed
- stage, verify, and atomically publish remote gate inputs
- resolve --repo to the monorepo root when its packages share the remote

## [0.538.4] - 2026-12-09

### Fixed
- finalize against the latest green regate and keep red gate output
- reconnect the Lab tunnel before refusing live admissions

## [0.538.3] - 2026-12-09

### Fixed
- restore an unpublished Cook's destination and name leftovers in recovery

## [0.538.2] - 2026-12-09

### Fixed
- stop Cook from publishing under the issue title when the review form is unavailable
- keep closing directives whose target is quoted or bracketed

## [0.538.1] - 2026-12-09

### Fixed
- refuse a claimed PR head before detaching; allow a fresh branch with the PR as context

## [0.538.0] - 2026-12-09

### Added
- add `component deps hydrate` to prepare a worktree from the lockfile-keyed output cache

### Changed
- resolve Cook attempt recipes by owner only, drop the directory scan

### Fixed
- warn when caller gates skip a component's default_verify_gates

## [0.537.0] - 2026-12-09

### Added
- print a past Cook's replay command from its admitted argv

### Fixed
- name the missing Cook argument and refuse undestined --detach synchronously

## [0.536.16] - 2026-12-09

### Fixed
- gate the resolved checkout for unregistered --repo and refuse non-Git Lab candidates at admission

## [0.536.15] - 2026-12-09

### Fixed
- wait for a known usage-cap reset instead of failing the Cook

## [0.536.14] - 2026-12-09

### Fixed
- stop treating closing phrases in task issue prose as Cook PR closing directives
- resolve a Cook attempt's recipe directly instead of scanning every recipe

## [0.536.13] - 2026-12-08

### Fixed
- prune released run and Cook directories in terminal-run retention

## [0.536.12] - 2026-12-08

### Fixed
- merge a green head that is behind when the merge is clean and files are disjoint

## [0.536.11] - 2026-12-08

### Fixed
- end red-gate Cooks as gate_failed instead of a controller failure

## [0.536.10] - 2026-12-08

### Fixed
- preserve symlinks in snapshot archives and rebuild flattened extension caches
- enforce the configured reconstructable-artifact reserve and prune Homeboy's data root before refusing
- report findings as findings when one producer fails to run
- resolve phpcs.xml.dist refs relative to the ruleset file

## [0.536.9] - 2026-12-08

### Fixed
- stop the attached Lab job wait from retaining and re-copying its event log
- clear promotion_progress.active when a promotion ends or its run settles
- accept green regate proof after lab transport failure

## [0.536.8] - 2026-12-08

### Changed
- select orchestration sweep candidates without decoding lifecycle history

### Fixed
- keep the daemon storage pass within its maintenance budget

## [0.536.7] - 2026-12-08

### Changed
- one observer of the publication target

### Fixed
- verify published delta equals the candidate delta and stop update-ref on the checked-out branch

## [0.536.6] - 2026-12-08

### Changed
- one typed pending-resource-admission record
- one blocking-reason label and pressure-over-capacity precedence

## [0.536.5] - 2026-12-08

### Changed
- one refusal classifier: AdmissionVerdict absorbs substrate_wait transient checks
- derive Cook readiness projections from the admission verdict

### Fixed
- runner pressure is never a bounded runner wait
- enforce the Cook continuation deadline through one owner and record gate restarts

## [0.536.4] - 2026-12-07

### Fixed
- track Lab gate output as progress and keep a live run in flight when its controller fails
- keep the session watcher off the output pipes so fast-exit remote commands return promptly
- admit Lab-placed controller steps against Lab capacity, not local host pressure
- Lab capacity and pressure wait through one admission verdict; deadlines start at execution

## [0.536.3] - 2026-12-07

### Fixed
- run one Cook admission validation for preview, submit, --detach and the detached child

## [0.536.2] - 2026-12-07

### Fixed
- mint fresh hydration runner-exec IDs when a prior pass is terminal
- fast-forward an unmoved PR head instead of re-verifying against the moved base branch
- carry controller-only component extensions into Cook's injected lint gate
- print the human plan for cook --preview by default
- don't treat extra non-configured remotes as a Cook repository identity conflict

## [0.536.1] - 2026-12-07

### Fixed
- reject unknown keys on set and remove retired keys from the file

## [0.536.0] - 2026-12-07

### Changed
- remove the Cook tracker-note feature

### Fixed
- show execution-step runner wait for running Cooks
- kill remote commands when the controller session dies and honor SIGTERM on untimed execute paths

## [0.535.5] - 2026-12-06

### Fixed
- retain lint gate findings for status, evidence and gate-fix prompts
- stop base-red Cooks looping on recover
- cap glibc malloc arenas and trim after terminal jobs so the daemon returns freed memory
- sync symlinked provider commands by their target; name readiness failures

## [0.535.4] - 2026-12-06

### Fixed
- bound controller memory for Cook gate bundling

## [0.535.3] - 2026-12-06

### Fixed
- scope a plain review lint gate to the Cook base like CI's differential lint
- refuse a recovery continue that makes no progress

## [0.535.2] - 2026-12-06

### Fixed
- run transports from the config root so a deleted Cook worktree can't drop alerts

## [0.535.1] - 2026-12-06

### Fixed
- give moved-target re-verification a real verdict on recover

## [0.535.0] - 2026-12-06

### Changed
- fail closed instead of falling back to in-place when release_layout is declared

### Fixed
- record progress and admission waits for publication re-verification gates

## [0.534.1] - 2026-12-06

### Fixed
- settle a Cook whose target already contains its candidate as superseded

## [0.534.0] - 2026-12-06

### Added
- infer package-scoped Cook test gates

### Fixed
- attribute attempt timings and consolidate Lab gate preflight
- keep Lab admission within budget and hold transient capacity in the queue
- cancel stops the Cook process tree and releases its worktree lease
- admit cook-batch instance before gate preflight

## [0.533.1] - 2026-12-06

### Changed
- delete orphaned bench_setting_presets

### Fixed
- print one Lab handoff and show workload logs
- show immutable candidate changes in Cook review
- readiness probes starve gate CPU; retried materialized roots never settle
- treat a transport's intentional 'skipped' result as final, not unconfirmed
- let recover take over a stuck queued owner and name the queue blocker in diagnose
- reclaim stale owners after reboot and record host-interrupted gates as interrupted
- read workflow instance status from the durable ledger, never the daemon
- resolve the launchable executable after an upgrade
- re-admit queued Cook attempts after admission transport loss
- skip pre-resolving shell-expanded HOMEBOY_LINT_BASE and name the rejected argument in gate deferrals
- report action, exit status, and output for failed materialization children

## [0.533.0] - 2026-12-06

### Added
- cook accepts repeated --repo for linked multi-component tasks

### Fixed
- never downgrade a managed release symlink on a failed release-layout precondition

## [0.532.0] - 2026-12-05

### Changed
- host-owned /placement/local policy replaces per-feature local_execution keys

## [0.531.10] - 2026-12-05

### Fixed
- ship lands operator-published PRs against the Cook's gated candidate

## [0.531.9] - 2026-12-05

### Fixed
- re-materialize a retired PR-rework workspace from the PR head

## [0.531.8] - 2026-12-05

### Fixed
- never ship a stale head; always check base freshness before merging

## [0.531.7] - 2026-12-05

### Fixed
- count resumable workflow jobs as re-adoptable so convergence stops deferring

## [0.531.6] - 2026-12-05

### Fixed
- exit 2 on lint infrastructure failures so Cook gates stay retryable

## [0.531.5] - 2026-12-05

### Fixed
- never cost in-flight work when replacing a runner daemon
- replace unmaintained serde_yml/libyml with serde_yaml_ng
- report a stopped daemon as daemon_unavailable and recover stale attempts through their mission
- accept dead-owner attempt recovery under its bound submission identity
- reap provider descendants that leave the process group on attempt teardown
- restore the destination after every gate round
- stop publication when a command gate fails on base
- restore build after concurrent superseded-continuation changes

## [0.531.4] - 2026-12-05

### Fixed
- keep nested-component files out of changed-file lint scope
- settle a resumed or workspace-less Cook as superseded when its task was resolved outside Homeboy
- gate preflight skips bash assignments; --preview runs the executable check
- accept portable /dev paths in gates and check gates before detached handoff

## [0.531.3] - 2026-12-05

### Fixed
- publish on the verified tip instead of chasing a moving target

## [0.531.2] - 2026-12-05

### Fixed
- settle transport-retried attempts as superseded instead of alerting

## [0.531.1] - 2026-12-05

### Fixed
- keep attached exec alive through transport outages and report daemon cancellation
- end a Cook as superseded when its task was resolved outside Homeboy
- requeue Cooks when Lab capacity is exhausted

## [0.531.0] - 2026-12-05

### Added
- land Cook batches in rank order

## [0.530.3] - 2026-12-05

### Changed
- one owner for the pinned Cook base SHA, plus a pinned-candidate gate regression test

### Fixed
- skip shell-defined functions in gate executable preflight
- name the binding admission gate and project the base_gates phase
- stall watchdog names the recorded wait and stops paging capacity queues
- reclaim a finished branch claimant at another path, preserving its residue

## [0.530.2] - 2026-12-05

### Changed
- slim homeboy rig to its lifecycle commands
- delete the orphaned bench responsiveness sidecar chain

## [0.530.1] - 2026-12-05

### Fixed
- carry the runner's Playwright host platform override into Lab gates

## [0.530.0] - 2026-12-04

### Added
- weight gate admission by measured CPU demand with a light lane

### Changed
- serve bench controls as workload settings and drop dead HOMEBOY_BENCH_* inputs

### Fixed
- flush the Cook ID before admission
- cook-batch children resolve auto placement like single Cooks
- keep unexecuted re-verification gates retryable

## [0.529.8] - 2026-12-04

### Fixed
- give Lab orchestration steps a light admission lane and name the pressured host

## [0.529.7] - 2026-12-04

### Changed
- resolve checkout-less release components once, concurrently

### Fixed
- release CLI-absorbed breaking commits as minor when the action contract holds
- materialize Lab gate workspaces from the pinned candidate, not the live checkout
- admit preflight-only gate jobs in a light lane and reuse passing preflights
- rename adopts the id the checkout manifest declares
- keep a re-raised controller failure's typed cause

## [0.529.6] - 2026-12-04

### Fixed
- never report a Cook succeeded when its declared gates or publication did not happen

## [0.529.5] - 2026-12-04

### Changed
- Hydrate gate dependencies from the checkout's own component; roll up environment gate failures as unavailable

## [0.529.4] - 2026-12-04

### Fixed
- pin an explicit --cwd Cook base to the worktree HEAD
- gate ordered PR batches and verify drop recommendations
- reject duplicate submissions before runner admission
- show the published commit and verified target
- add fast Cook summaries and find finished Cooks
- stop before dispatch when the task PR is merged or closed
- serialize shared asset installs across parallel update units

## [0.529.3] - 2026-12-04

### Fixed
- re-verify candidates when the publication target moves
- batch children derive their worktree from --head; a disagreeing --to-worktree names the flag to drop

## [0.529.2] - 2026-12-04

### Fixed
- record the verdict when a gate's deadline cancel loses the race to completion

## [0.529.1] - 2026-12-04

### Fixed
- coalesce concurrent declared-base fetches and give lock waiters a real fetch budget
- refuse stacked PRs before worktree provisioning

## [0.529.0] - 2026-12-04

### Added
- list each preview gate with its source

### Fixed
- read ship baseline checks from the PR's base branch
- infer --kind agent-task from Cook discovery flags and accept --kind cook
- route component deps to its JSON handler instead of panicking

## [0.528.2] - 2026-12-04

### Fixed
- resolve notification routes through the default transport's resolver

## [0.528.1] - 2026-12-04

### Fixed
- free the PR branch by removing clean worktrees on finalize
- count only running daemon jobs as held capacity slots

## [0.528.0] - 2026-12-04

### Changed
- trace runs only as a workload kind

### Fixed
- show why a Cook notification failed and how its retries are going in Cook status
- resolve --runner to in-place execution inside runner-hosted gates

## [0.527.0] - 2026-12-04

### Added
- wait for lint/test results at a terminal and name follow-up commands in handoffs
- derive test gates from GitHub PR workflows when a component has none

### Fixed
- stop suggesting recovery for Cook input errors

## [0.526.0] - 2026-12-04

### Added
- status --batch shows one compact row per cook-batch child
- prefer Lab for full-suite review runs and classify host-only test failures

### Changed
- move benchmarks onto the generic workload engine

### Fixed
- settle gates against the sealed extension provenance, not the live install
- run the runner phase with the newly installed controller
- bound runner extension sync by one phase deadline
- stop deterministic Lab dependency failures before provider dispatch

## [0.525.1] - 2026-12-04

### Fixed
- run the changed-crate gate under cargo-nextest

## [0.525.0] - 2026-12-04

### Added
- cook-batch --manifest for tasks outside GitHub

### Changed
- run Cook base gates lazily, only to classify failing candidate gates

## [0.524.4] - 2026-12-04

### Fixed
- converge connected runners without cancelling in-flight jobs

## [0.524.3] - 2026-12-04

### Fixed
- fail a stalled release download fast and resume it

## [0.524.2] - 2026-12-04

### Fixed
- name the holder of every timed-out bounded lock
- expose stalled Cook continuations and skip already-published candidates

## [0.524.1] - 2026-12-04

### Fixed
- read the Cook cancellation fence without the store lock
- keep control-plane effect terminal rows bounded
- persist gate heartbeats once a minute instead of every tick

## [0.524.0] - 2026-12-04

### Added
- add require-pass baseline policy so a red base never excuses a gate

### Fixed
- reuse hydrated dependencies across Cook attempts

## [0.523.1] - 2026-12-04

### Fixed
- regate the harvested candidate after a PR rebase
- announce cleanup runs only when they do not pass
- name gate-failed outcome in the status headline
- keep each child's observed state when the deadline passes
- cancel attached execs on interrupt only from the runner exec CLI
- bound each transport attempt below the outbox in-flight lease

## [0.523.0] - 2026-12-04

### Changed
- rename batch-land to ship

## [0.522.0] - 2026-12-03

### Changed
- consolidate Homeboy commands under their owners

## [0.521.2] - 2026-12-03

### Fixed
- admit over an orphaned task worktree, reclaiming or preserving it
- follow the owned Cook attempt without masking recovery
- classify Cook feedback retries as operator rework

## [0.521.1] - 2026-12-03

### Fixed
- validate Lab gate environment at admission and stop on runner validation errors

## [0.521.0] - 2026-12-03

### Changed
- make fuzz an extension-declared workload

## [0.520.3] - 2026-12-03

### Changed
- Release the Cook driver before joining its base-gate observation

### Fixed
- report bytes reclaimed by resource lifecycle deletions

## [0.520.2] - 2026-12-03

### Fixed
- ship sealed gate extension packages without snapshot excludes
- let recover replace a recovery step whose job already finished

## [0.520.1] - 2026-12-03

### Fixed
- scope test dependency hydration to the selected package
- reclaim orphaned Cook baselines in unattended retention
- acknowledge a workflow Cook step refused before its Cook record existed

## [0.520.0] - 2026-12-03

### Added
- split dependency hydration into cache-wait and install phases

### Fixed
- start auto-launched daemons under the user manager even without XDG_RUNTIME_DIR

## [0.519.18] - 2026-12-03

### Fixed
- record how a killed step child ended instead of 'exit status unknown'
- reject gate-environment feature skew at admission and converge lagging runners
- name the orphaned task worktree path in the admission error

## [0.519.17] - 2026-12-03

### Changed
- consolidate bounded I/O and shared helpers

## [0.519.16] - 2026-12-03

### Changed
- consolidate Git common-dir, repo paths, and SHA display

### Fixed
- project --extension extensions into isolated Cook gates

## [0.519.15] - 2026-12-03

### Fixed
- reject a blank prompt from any source before dispatch
- name the failed gate's reason per attempt and the generated-path contract on dirty trees
- surface dependency setup failures and keep artifact downloads out of cwd
- queue Cook feedback without waiting for recovery
- explain why Cook regating is refused
- migrate legacy Cook continuation schedulers

## [0.519.14] - 2026-12-03

### Changed
- remove redundant forwarding functions

## [0.519.13] - 2026-12-03

### Fixed
- unify PID liveness checks

## [0.519.12] - 2026-12-03

### Changed
- unify owner liveness and remove locked write twins

### Fixed
- treat runner capacity_reached as retryable admission, not invalid input

## [0.519.11] - 2026-12-03

### Changed
- consolidate lifecycle record annotations

## [0.519.10] - 2026-12-03

### Fixed
- run extension setup after toolchain provisioning

## [0.519.9] - 2026-12-03

### Fixed
- bound automatic-retention workflow output

## [0.519.8] - 2026-12-03

### Changed
- store slice 3 daemon custody in typed run owners

## [0.519.7] - 2026-12-03

### Fixed
- share package cache keys across exact-ref source modes
- stabilize manual preflight, Lab prune, and baseline tests

## [0.519.6] - 2026-12-03

### Fixed
- a cancel during promotion ends it without re-gating or publishing
- resume automatic repo-artifact retention across passes
- use the core Git API in the pre-apply Cook recovery test
- gate recovered Cook candidates before requiring a title

## [0.519.5] - 2026-12-02

### Fixed
- route every Git and GitHub CLI call through the core transport-aware API

## [0.519.4] - 2026-12-02

### Fixed
- repair candidate-code gate failures through Cook feedback

## [0.519.3] - 2026-12-02

### Changed
- store the remaining process owners as typed run owners

### Fixed
- route Git and GitHub CLI calls through core
- reclaim expired agent-task executor evidence

## [0.519.2] - 2026-12-02

### Fixed
- keep private upload temporary basenames short

## [0.519.1] - 2026-12-02

### Fixed
- reclaim orphaned Cook baseline worktrees
- preserve candidates across gate-feedback retry failures
- reclaim abandoned materialization stages

## [0.519.0] - 2026-12-02

### Changed
- consolidate recover flags by operator intent

### Fixed
- stage the repository root for subdirectory review-test paths

## [0.518.4] - 2026-12-02

### Changed
- seal typed attempt fields behind lifecycle transitions (#19768, slice 2)

### Fixed
- read nextest status lines as test results in gate failure evidence
- recover gate-green Cooks according to pending feedback
- registry repair keeps other-schema records and restores readable quarantines

## [0.518.3] - 2026-12-02

### Fixed
- reuse locked WordPress dependencies in comparison checkouts

## [0.518.2] - 2026-12-02

### Fixed
- keep runner configuration env out of review-test requests
- refuse hydration when the host package manager does not satisfy the declared version

## [0.518.1] - 2026-12-02

### Changed
- observe base gates concurrently with the provider instead of blocking dispatch
- unify Cook publication and type gate proofs

### Fixed
- honor explicit issue closures and omit unfilled PR template sections
- restore generated files after gates and exclude them from candidates
- release finished Cook worktrees from registry-active state so cleanup reclaims their build output
- per-component gate timeout, actionable timeout outcome, no identical re-gate
- give the release catalog page a 30s budget

## [0.518.0] - 2026-12-02

### Added
- add `agent-task list --active` with one row per in-flight Cook

### Fixed
- resolve checkout-less component releases by SemVer
- reuse completed baseline admissions without locking
- show recorded gate failure output and hydration steps in diagnose and status
- give every category a turn in a bare sweep and skip non-git roots by name

## [0.517.9] - 2026-12-02

### Fixed
- fast batch status for --all and multiple Cook IDs
- stop a terminal continuation worker at the Cook cancellation fence

## [0.517.8] - 2026-12-02

### Changed
- run-again recovery steps 5 → 3 (Continue{rearm}, Retry{replaces_checkpoint}, Relaunch)

## [0.517.7] - 2026-12-02

### Changed
- one derived CandidateProof decides every publish entry

### Fixed
- admit Lab gates by reserved CPU weight, not one slot per job
- admit distinct-prompt Cooks on one task URL as derived slices and refuse duplicates at submit

## [0.517.6] - 2026-12-02

### Fixed
- keep upstream commits out of harvested and gate-guided candidates
- local dispatch queues on hot pressure only behind a running local dispatch
- reclaim idle caller Cargo targets under XDG cache and $HOME
- skip entries that vanish mid-walk in path usage measurement
- report skipped no-PHPUnit runs to core and keep undeclared test-*.php out of the inventory
- restore homeboy-agents test build on main (CookOutcome.exit_code is Option)
- use the PR head when a PR-URL Cook's --to-worktree doesn't match
- give a gate-green candidate_recoverable Cook a legal forward action
- show gate failure summaries and report gates stopped by a Cook cancel as cancelled
- count descendant activity as provider progress only while a tool call is in flight
- wait through transient Lab capacity at Cook preacceptance
- keep merge shape for PR-rework base merges and gate against the merged target
- rebase stale annotations over concurrent state advances instead of failing the run
- classify an unresolvable --changed-since base ref as a gate-environment failure
- stop recover on a repeated deterministic blocker and stop billing recovery waits as agent time
- start gate wall-clock budget at spawn and stop re-gating timeouts under identical conditions

## [0.517.5] - 2026-12-02

### Fixed
- fail publication when the remote branch does not hold publication_sha

## [0.517.4] - 2026-12-02

### Changed
- Wave 11.1: one verify step — fold ReplaceGates into regate with operator gates

### Fixed
- publish zero free slots and the winning constraint when admission is held
- prune stale missing-path branch claimants instead of refusing admission
- settle formless recovered candidates without a publication title before gates

## [0.517.3] - 2026-12-02

### Changed
- store runner and promotion custody as typed run owners
- seal detached handoff and Cook continuation behind typed transitions

### Fixed
- scope Cook dependency hydration to verify gates and classify install failures as runner faults
- make --preview refuse a Cook without operator gates exactly like the real run
- stop recording Cook notifications as delivered when the transport never confirmed them
- skip candidate-added files in --changed-since baseline measurement

## [0.517.2] - 2026-12-01

### Fixed
- revert tree-CPU liveness threshold that killed working providers
- let recover publish a title-less gated candidate with --title

## [0.517.1] - 2026-12-01

### Fixed
- re-gate unavailable gates before settling, and bound hermetic tests by stall
- settle a published continuation owner before announcing its terminal outcome

## [0.517.0] - 2026-12-01

### Added
- reclaim caller-created Cargo targets and size unrecorded worktrees

### Fixed
- show each failed gate's agent feedback above its output excerpt in the gate-fix prompt
- count descendant activity as provider progress only when tree CPU does real work
- host-wide transport env instead of runner unit env
- provider progress keeps the run heartbeat and status agent time live

## [0.516.0] - 2026-12-01

### Added
- announce a succeeded step's notify output once

### Changed
- the attempt record owns the execution placement decision, stored once
- derive provider runtime from provider_executions as the one store

### Fixed
- make one agent-task cancel terminal for a continuing Cook
- warn about an unconfigured transport only on delivery

## [0.515.1] - 2026-12-01

### Fixed
- remove supervisor SIGTERM and exec-image races behind flaky workspace tests

## [0.515.0] - 2026-12-01

### Added
- run small changed-since lint/test locally, add runner job show, clarify agent-task lifecycle help

### Fixed
- keep running ordered gates after an unavailable gate
- record the detached Lab remote agent run as a span
- key in-flight Cook dedupe on task URL plus head branch
- title harvested candidate commits with the agent's review-form title
- losing the race to drive a Cook is no longer recorded as a Cook failure
- publish a pinned candidate without depending on the worktree checkout
- honor --placement for recover --regate gates
- default homeboy Cooks to a changed-crate test gate instead of the full review test suite
- derive cook item state from the child Cook and treat cancelled gate jobs as one recoverable state
- Running Cooks are opaque: live gate phase in status, stall diagnosis, publication deadline with recover takeover, cook IDs in runner job list
- render one line per gate with a single plain candidate verdict
- show command, exit code and output tail in runner job logs for running and finished jobs
- render the commit plan on CI-owned and invalid dry-run previews

## [0.514.0] - 2026-12-01

### Added
- add recover --cancel-step/--replace-step and live recovery-step progress

### Fixed
- Wave 9.5: runner/job identity owned by lab_handoff; derive handoff authority from state
- Wave 9.4: Cook status label stored once (settled_status from four sources → outcome)
- post Cook tracker notes on pull request trackers
- remove load- and env-race flakes from workspace lib tests
- accept path-valued and session-context keys in printable runner env

## [0.513.0] - 2026-12-01

### Added
- render session sender from runner env into the service unit

## [0.512.9] - 2026-12-01

### Fixed
- list full evidence refs in diagnose causal chain
- keep re-sent cook feedback pending for its queued rework

## [0.512.8] - 2026-12-01

### Fixed
- show the failing test in CI feedback and follow CI activity instead of a one-hour poll cap

## [0.512.7] - 2026-12-01

### Fixed
- show the terminal notification outcome on the Cook summary
- reuse admission base observations for candidate gate comparison
- Cook publication title prefixes tracker titles with 'fix:' instead of requiring a conventional subject
- key baseline admission cache on gate input content, not per-Cook paths
- show cook-batch --placement lab in help and pin that global placement never offloads the batch
- infer changed-component test gate for monorepo Cooks
- exclude pure renames (R100) from changed-since scope
- count overlapping Cook spans once and bill enclosing Lab waits as agent time
- reject a route the transport refuses at launch

## [0.512.6] - 2026-12-01

### Changed
- make the typed detached handoff the sole owner of unmaterialized Cook admission
- write published Cook state once; delete read-time Published→Succeeded overrides
- delete stored eligibility, lifecycle.heartbeat and notification re-arm nobody reads

### Fixed
- reclaim repo artifacts incrementally and sweep unrecorded worktrees with resumable cursors

## [0.512.5] - 2026-11-30

### Fixed
- keep unknown single-brace text in cook-batch prompt templates
- tell the agent its session is not the gate environment
- Cook readers say why a gate failed
- link the provider session transcript as executor evidence
- plan a new release for an explicit --bump with no source changes

## [0.512.4] - 2026-11-30

### Fixed
- Cook self-review runs on the controller, so Lab-placed Cooks skip it silently
- homeboy-agents lib tests overflow the stack and depend on the local environment

## [0.512.3] - 2026-11-30

### Fixed
- record a finished action's result across an expired effect lease instead of wedging the Cook
- validate cook-batch prompt templates and plan before the Lab handoff
- route publish refusals for timed-out Cook gates to operator-gate regate
- reclaim a task worktree whose only dirt is a preserved Cook candidate

## [0.512.2] - 2026-11-30

### Fixed
- hand the continuation claim over before the red-CI hand-back
- refuse to publish a Cook candidate while operator feedback is unconsumed
- keep Cook blocker and compact action count consistent with live recovery
- preserve structured validation_dependencies entries in checkout overlay

## [0.512.1] - 2026-11-30

### Fixed
- render accepted inherited gate failures in Cook PR Verification
- Wave 8.5: Cook continuation as one typed record field, each fact stored once
- classify declared Cook policy failures in diagnose and honor their legal action set

## [0.512.0] - 2026-11-30

### Added
- add workflow status and give Cook candidate commits the configured identity

### Fixed
- stop Cook retries when a gate fails for infrastructure reasons
- retake a stale effect lease and publish a gated candidate instead of reconciling it to durable failure
- one owner decides whether a Cook-owned PR can be reworked by a new Cook

## [0.511.7] - 2026-11-30

### Fixed
- classify commits by conventional-commit header, not subject prefix
- preserve existing candidates when a Cook mission or workflow is cancelled
- validate --verify-file programs at Cook admission, not only on the runner

## [0.511.6] - 2026-11-30

### Fixed
- route review feedback past a settled CI receipt
- regate Cook candidates whose gates never ran

## [0.511.5] - 2026-11-30

### Fixed
- send preset and --setting values through one settings path
- don't fence a Cook attempt that already ran behind a cancelled handoff parent

## [0.511.4] - 2026-11-30

### Changed
- pin rustup toolchain for cargo fmt gate fixture and fix pid-file race

### Fixed
- Lab promotion gates materialize the candidate commit
- use the hygiene validation_dependencies parser for checkout settings

## [0.511.3] - 2026-11-30

### Fixed
- admit a new Cook on an owned PR once its owner can be succeeded
- build the workspace tree from the checkout's own index

## [0.511.2] - 2026-11-30

### Fixed
- diff gates from the target merge base when a candidate keeps the old PR head

## [0.511.1] - 2026-11-30

### Fixed
- retry a follow-up of a candidateless attempt from its own workspace

## [0.511.0] - 2026-11-30

### Added
- hand red Cook CI back to the agent and resolve CI without an operator
- homeboy git baseline runs a command against the base without git stash
- opt-in Cook self-review before publishing

### Fixed
- hand operator feedback to detached attempt dispatch
- give Cook review feedback a fresh attempt budget and one admission rule
- keep a handed-off Cook parent live and let recover finalize its child's candidate

## [0.510.0] - 2026-11-30

### Added
- lead Cook output with its run id

### Fixed
- name the failing test when a Cook gate is a nested homeboy review

## [0.509.4] - 2026-11-30

### Fixed
- pin RUSTUP_TOOLCHAIN to the cached gate toolchain

## [0.509.3] - 2026-11-30

### Fixed
- record release tag commit SHA as release artifact source_commit
- hash component env into the build cache key instead of disabling reuse
- include working-tree edits in local review lint --changed-since

## [0.509.2] - 2026-11-30

### Changed
- #19566 (merged red, breaks status purity on main)

### Fixed
- allow declared local_workspace_dependencies in file: dependency preflight
- agent-task status: report the real pre-provider wait (readiness probes, baseline gate admission/lock, Lab materialization) instead of 'queued' with null waiting_for
- isolate Cook provider homes and retain timeout evidence
- let exit-zero declared test plans prove repros and rank parsed counts over skip text
- keep legacy subpath installs verifying and report package drift through Lab freshness
- refuse a second Cook for a task URL with one in flight
- announce published Cooks as completed instead of needs attention
- keep a materialized Cook root live and settle it from its attempt

## [0.509.1] - 2026-11-29

### Changed
- drop duplicate fuzz result envelope and source fuzz schema IDs from core contract export

### Fixed
- attribute lifecycle lock contention and keep retries typed
- prefer verified release assets for version-pinned deploys
- preaccept Lab before provisioning a worktree
- bind rig offload to the selected installed source
- distinguish successful commands from passed tests

## [0.509.0] - 2026-11-29

### Added
- attribute resource usage and show top I/O consumers

### Fixed
- show public environment defaults with provenance
- use one version cohort across hotspot sections

## [0.508.5] - 2026-11-29

### Fixed
- read heredoc bodies in Cook gates as data, not shell words

## [0.508.4] - 2026-11-29

### Fixed
- resolve artifact references against the campaign root
- stop failed runner upgrades from restarting shared Lab daemons

## [0.508.3] - 2026-11-29

### Fixed
- Hotspots: stop counting child run time as parent wait_for_child self time

## [0.508.2] - 2026-11-29

### Fixed
- preserve Cargo freshness for unchanged gate sources
- preserve the scoped changed-file manifest through lint
- bound runner exec artifact transfers

## [0.508.1] - 2026-11-29

### Fixed
- preserve Lab preflight readiness and failure evidence
- hydrate changed-since comparison checkouts

## [0.508.0] - 2026-11-29

### Added
- add named benchmark setting presets
- require Lab for configured portable command classes

### Changed
- preview cascade releases before applying them
- type campaign metadata outcome signals
- make terminal-run retention bounded and resumable
- Isolate Homeboy core tests that share process state

### Fixed
- rewind a destination ref the candidate advanced before promotion
- place a co-located Lab's Auto Cook locally before admission
- replay snapshot refresh setup failures from the original source
- persist the Cook outcome on the root record
- recover failed feedback attempts against the published PR
- keep untracked files in nested changed-since scope
- preserve Lab placement when retrying failed Cooks
- honor checkout homeboy.json validation_dependencies in local extension runs
- report and retry silent private upload failures
- report promotion failures in the default result
- register multisite E2E bundles on success and failure
- let Cook candidates delete non-portable symlinks they inherited from the base
- detect shared remote path ownership
- report archive backup cleanup failures as warnings

## [0.507.3] - 2026-11-29

### Fixed
- let accepted inherited gate failures pass ordered fail-fast
- read Lab host telemetry from the daemon /version envelope

## [0.507.2] - 2026-11-29

### Fixed
- diagnose prepared releases missing a tag
- report snapshot drift against the original checkout

## [0.507.1] - 2026-11-29

### Fixed
- keep isolated temp paths short enough for Unix sockets
- report checkout-less GitHub release lookup failures
- resolve registered sources independently of the caller directory
- keep component discovery out of placement preflight
- prevent Linux scope cleanup from signaling reused PIDs
- publish Homeboy recovery commands when reconciliation fails
- remove chat-bridge assumptions from Homeboy core
- rework published Cook feedback through its PR

## [0.507.0] - 2026-11-29

### Added
- add a compact stale-source inventory

### Changed
- make workspace sync output compact by default

### Fixed
- probe migration + self-delegated system units
- preserve declared bench paths alongside immutable refs
- persist safe baseline ratchet improvements

## [0.506.2] - 2026-11-29

### Changed
- consolidate overlapping behavior coverage
- prune promotion, finalization, and dossier tests by behavior
- prune overlapping scheduler and provider coverage
- prune duplicate gate coverage by behavior

### Fixed
- auto-adopt a healthy replaced daemon lease on connect
- expose prepared packages in exact-ref outdated previews

## [0.506.1] - 2026-11-29

### Changed
- remove unreachable Cook lifecycle metadata paths

### Fixed
- refill build lanes as nodes finish and report build timing
- skip entries that vanish mid-snapshot and make installed-extension Lab handoffs workspace-less
- collect resource telemetry on the active runner daemon
- keep queued recovery steps from terminal-linked retirement
- surface replay materialization failures and keep recipe-only Cooks recoverable
- lead queued Cook output with its own id and redact Lab pressure holders

## [0.506.0] - 2026-11-29

### Added
- attribute Cook and controller job wall time with durable phase spans

### Fixed
- reuse Cargo gate targets without copying artifacts

## [0.505.0] - 2026-11-29

### Added
- reuse lockfile-keyed dependency installs

### Changed
- prune duplicate Cook service coverage
- prune duplicate lifecycle regression tests
- prune duplicate lifecycle tests by behavior
- prune overlapping agent-task service tests

### Fixed
- explain and bound runner pressure waits
- synchronize flaky lifecycle and workspace lock tests
- recover Cook attempts after agent execution
- validate shipped scripts and restore release coverage

## [0.504.4] - 2026-11-29

### Fixed
- canonicalize ESLint paths and reject invalid baseline measurements
- treat in-worktree monorepo siblings as current validation dependencies

## [0.504.3] - 2026-11-29

### Fixed
- route owned PR rework through the publishing Cook
- keep queued hydration alive and retry runner cancellations

## [0.504.2] - 2026-11-29

### Fixed
- allow concurrent providers to use private Cargo targets
- one pressure predicate for gate and Cook admission lanes

## [0.504.1] - 2026-11-28

### Fixed
- run owning crate tests for Rust fixture changes
- retry transient Cook admission failures
- prevent Cook recovery from deadlocking on retry
- queue --placement lab cook-batch on a waiting Lab instead of refusing

## [0.504.0] - 2026-11-28

### Added
- add workflow-callable batch landing

### Changed
- make detached handoff a typed lifecycle transition

### Fixed
- make admission pressure units explicit
- recognize detached Cook roots by their typed handoff
- run monorepo sub-component gates from the repository root

## [0.503.0] - 2026-11-28

### Changed
- unbreak main after the job inventory probe
- verify offline curl exits with stdin open
- store execution custody in one typed field
- make offline release fixtures independent of stdin

### Fixed
- resolve publishing Cooks from pull request URLs
- render multi-line operator evidence and validate it before attesting
- follow monorepo release tags on update
- reject stale default-branch release plans
- resolve validation dependencies before lint
- initialize ci_job in the baseline dispatch test
- preserve extension setup timeout diagnostics
- resolve stale task worktrees with the controller manifest
- make --replace env replace the configured map
- bound high-cardinality JSON detail
- prevent JSON output from overwriting fetched artifacts
- notify routed Cook terminal failures
- reject misplaced helper names before planning

## [0.502.1] - 2026-11-28

### Fixed
- probe the job inventory without the full /jobs ledger

## [0.502.0] - 2026-11-28

### Added
- let rig up run from an explicit local package

### Changed
- retire preview metadata and the Cloudflare deploy registration
- remove the unused recover component flag
- centralize run-owner liveness
- ratchet top-level run metadata keys

### Fixed
- make failed SHA cache cleanup work without checkout
- require the full test suite for new releases
- honor .buildignore in ZIP completeness checks
- warn when Homeboy binaries shadow each other on PATH
- report shared Cargo target contention before provider launch
- materialize rig dependencies before workloads
- derive child worktree handles from the resolved component
- tag merged release PRs during head finalization
- make job listing easier to find
- name the failed live-lease adoption check
- honor --replace for secret_env
- make human status readable and stream exec output
- report current Cook admission blockers

## [0.501.4] - 2026-11-28

### Fixed
- skip dependency refreshes with unsafe ranges
- auto runs a Cook locally on a co-located Lab whatever its admission state

## [0.501.3] - 2026-11-28

### Fixed
- provider evidence shares the gate-input size limit
- restore declared install outputs for an already-installed lockfile

## [0.501.2] - 2026-11-28

### Fixed
- inherit extension build environments and retry staging stat races
- stop scanning every repository worktree when publishing an aggregate
- count only commands that can change a Cook as friction interventions

## [0.501.1] - 2026-11-28

### Fixed
- install the Ctrl-C handler once and fan out to every stop flag

## [0.501.0] - 2026-11-28

### Added
- publish incomplete candidates with operator acceptance evidence

### Changed
- centralize continuation decisions and work-job settlement

### Fixed
- honor successful terminal outcomes without exit codes
- continue published Cooks after operator feedback

## [0.500.3] - 2026-11-28

### Changed
- one identity-only CookService::advance entry instead of callers rebuilding options

## [0.500.2] - 2026-11-28

### Changed
- make the SQLite run row the single AgentTaskAggregate store

## [0.500.1] - 2026-11-28

### Changed
- avoid repeated process scans in admission history setup

### Fixed
- make partial publication retry-safe and expose partial success
- warn about lint overlap and separate local admission timing
- flag committed evidence notes during publication
- surface disconnected Lab gates as blocked with recovery guidance
- bound artifact markers and surface generic diagnoses
- reconstruct and rearm stranded terminal continuations

## [0.500.0] - 2026-11-27

### Added
- publish green incomplete candidates as partial deliveries

## [0.499.0] - 2026-11-27

### Added
- expose exec admission waits and queue deadlines

### Fixed
- report leftover processes killed during cgroup teardown
- bound workspace sync and report active stages

## [0.498.0] - 2026-11-27

### Added
- aggregate cook-batch child phases and stream batch progress

### Fixed
- bound promotion admission retries and expose stale lease owners
- cancel orphaned attached exec jobs and guard duplicates

## [0.497.33] - 2026-11-27

### Fixed
- reject divergent linked checkout sources

## [0.497.32] - 2026-11-27

### Fixed
- retain extension test artifacts across gate finalization

## [0.497.31] - 2026-11-26

### Fixed
- Cook attempts inherit the mission's Lab placement decision
- don't cancel queued pre-spawn Cook attempts while their driver is live

## [0.497.30] - 2026-11-26

### Fixed
- carry tested subcomponents' declared test secrets into Lab gates

## [0.497.29] - 2026-11-26

### Fixed
- hydrate cached extensions beside their declared shared assets

## [0.497.28] - 2026-11-25

### Fixed
- requeue interrupted zero-execution Cook attempts
- Deflake process-lifecycle and chaos tests (launcher crash, daemon/step chaos, sigterm, service cleanup)
- deflake heartbeat and deadline tests and protect SQLite from package scans
- hydrate job extension overlays in a runner-side content-addressed cache

## [0.497.27] - 2026-11-25

### Changed
- bump GitHub Actions off the Node 20 runtime

### Fixed
- a workflow row belongs to its active controller job, not its creator pid

## [0.497.26] - 2026-11-25

### Fixed
- bind an unclaimed Cook handoff placeholder to its live writer
- retry provider overloaded_error (529) as transient

## [0.497.25] - 2026-11-25

### Changed
- prune and fold execution, bundle, materialization and gate-transport tests file by file
- prune and fold low-value tests file-by-file (homeboy-lab-runner 5/12)
- prune implementation-restating and duplicate workspace/workload tests

## [0.497.24] - 2026-11-25

### Changed
- prune workspace snapshot, snapshots, types and util tests file by file
- prune and fold low-value tests in lab-runner slice 1/12
- prune and fold redundant agent-task gate and lifecycle tests

## [0.497.23] - 2026-11-25

### Changed
- prune and fold low-value tests in http_api, observation store and rig suites

## [0.497.22] - 2026-11-25

### Changed
- prune and fold staging-controller and lab-workspace tests
- prune and fold low-value tests file-by-file (homeboy-lab-runner 9/12)
- prune lab offload and preparation tests (6/12)
- prune and fold redundant tests in lab-runner slice 10/12
- prune and fold low-value tests file-by-file (homeboy-lab-runner 7/12)

## [0.497.21] - 2026-11-25

### Changed
- prune agent_task_service and control-plane tests file by file

## [0.497.20] - 2026-11-25

### Changed
- prune and fold homeboy-lab-runner connection tests file by file
- prune homeboy-agents agent_task tests file-by-file (9/15)
- prune agent_task_provider tests file-by-file (8/15)
- prune homeboy-agents scratch and orchestration tests file by file
- prune redundant tests in homeboy-lab-runner slice 3/12

## [0.497.19] - 2026-11-25

### Changed
- prune agent_task_service tests file-by-file (13/15)
- prune and fold low-value homeboy-agents scheduler and cook tests (wave 1 follow-up)
- prune and fold low-value tests in agent-task lifecycle, notify and promotion suites (6/15)
- prune and fold redundant contract tests (contracts 2/2)
- prune and fold homeboy-rig tests file-by-file (homeboy-rig 1/1)
- prune and fold homeboy-agents finalization and gate tests (2/15)
- prune homeboy-agents agent_task_service cook tests file-by-file (11/15)
- prune cook_tests file-by-file (homeboy-agents 12/15)

### Fixed
- Cook status/diagnose report a run with gates still running as candidate_recoverable, inviting a duplicate regate

## [0.497.18] - 2026-11-25

### Changed
- prune and fold low-value agent-task promotion, prompt and provider tests (7/15)
- prune and fold homeboy-fuzz tests file by file
- prune redundant lifecycle tests and stale history comments
- prune agent_task_lifecycle status/submit tests file-by-file

## [0.497.17] - 2026-11-25

### Changed
- prune redundant tests in remaining contract files
- prune and fold low-value tests in small crates (homeboy-error, paths, redaction, review, product-identity)

## [0.497.16] - 2026-11-25

### Changed
- prune homeboy-agents agent_task tests file-by-file (1/15)

## [0.497.15] - 2026-11-25

### Changed
- prune and fold low-value tests in rig, daemon, deps, installer, release and report suites (tests 5/6)

## [0.497.14] - 2026-11-25

### Changed
- prune and fold low-value homeboy-core git tests file-by-file

## [0.497.13] - 2026-11-25

### Changed
- prune and fold low-value tests in tests/core/rig (tests 4/6)

## [0.497.12] - 2026-11-25

### Changed
- prune and fold low-value tests in homeboy-core src/extension (9/22)
- prune and fold daemon, invocation, bench and component-script tests (tests 2/6)
- prune redundant tests in the tests/ wave 6 slice
- prune and fold src/extension invoke/lifecycle/lint tests
- prune and fold low-value tests in tests 1/6 slice
- prune and fold low-value contract-crate tests
- prune and fold homeboy-upgrade tests file by file (1/2)
- prune and fold homeboy-engine-primitives tests file-by-file
- prune and fold homeboy-version unit tests
- prune and fold homeboy-upgrade upgrade tests file-by-file (2/2)
- prune and fold low-value release planning tests (homeboy-release 3/4)
- prune workflow, workflow_recover and workspace tests

### Fixed
- Prune tests file-by-file: homeboy-deploy 1/2 (crates/homeboy-deploy/src, 199 tests)
- Prune tests file-by-file: homeboy-deploy 2/2 (crates/homeboy-deploy/src, 191 tests)

## [0.497.11] - 2026-11-25

### Changed
- prune and fold status, test, trace and upgrade command tests (wave 2, homeboy-cli 14/16)

## [0.497.10] - 2026-11-25

### Changed
- prune and fold homeboy-cli tests (wave 2, homeboy-cli 16/16)
- prune and fold homeboy-release executor and lifecycle tests (wave 2, homeboy-release 2/4)

## [0.497.9] - 2026-11-25

### Changed
- prune and fold low-value tests in homeboy-cli commands slice 10/16
- prune and fold low-value tests in homeboy-release (wave 2, 1/4)
- prune and fold command utils tests (wave 2, homeboy-cli 15/16)
- prune and fold low-value tests in homeboy-cli rig/runner slice 11/16
- prune and fold homeboy-cli command tests (wave 2, slice 13/16)

## [0.497.8] - 2026-11-25

### Changed
- prune and fold low-value homeboy-cli tests (wave 2, slice 1/16)

## [0.497.7] - 2026-11-25

### Changed
- prune route, json_output, lint and command tests to behavioral regressions
- prune fuzz, git and infra command tests file by file
- prune and fold low-value runner/runs command tests (homeboy-cli 12/16)

## [0.497.6] - 2026-11-25

### Changed
- prune low-value agent-task command tests (wave 2, homeboy-cli 4/16)
- prune and fold agent_task command tests (wave 2, homeboy-cli 2/16)
- prune and fold low-value tests in contract, control-plane, cook verdict, daemon, extension and fuzz command modules
- prune and fold agent-task status/run/dispatch tests (wave 2, homeboy-cli 3/16)
- prune and fold server, transfer, snapshot and sidecar tests (wave 2, slice 20/22)
- prune and fold homeboy-core project/runner/runtime tests (wave 2, slice 19/22)
- prune and fold low-value tests in ci, cleanup, component, config and contract commands
- prune and fold low-value bench, agent-task summary and build tests (wave 2, slice 5/16)
- prune and fold homeboy-core tests (wave 2, slice 21/22)
- prune worktree and provider tests file by file

## [0.497.5] - 2026-11-25

### Changed
- one collision check and one root builder for unmaterialized Cook admission
- prune restating and duplicate tests in api_jobs and artifact modules

## [0.497.4] - 2026-11-25

### Changed
- prune and fold low-value tests in homeboy-core slice 15/22

## [0.497.3] - 2026-11-25

### Changed
- prune redundant lab/workspace tests, dead command-prefix input, and history comments
- prune retired gate sentinel, test-only provider env wrapper and non-earning scheduler/gate tests
- prune notify, observation and reconcile tests file-by-file
- prune low-value trace, workload, gate and git tests file-by-file
- prune duplicate and low-value tests in homeboy-core observation

## [0.497.2] - 2026-11-25

### Changed
- prune redundant execution/connection tests and dead tunnel wrapper
- prune and fold low-value tests in output, paths, preflight, plan, process and project component modules
- prune and fold homeboy-core extension tests (wave 2, slice 11/22)
- prune low-value tests in engine, evidence manifest, execution and bench modules
- prune and fold low-value tests in extension test/trace modules
- prune restating and duplicate tests in daemon, defaults, deps and cli_tool

## [0.497.1] - 2026-11-25

### Changed
- prune dead code, low-value tests and history comments
- prune agent_task_service retired compat, dead code and low-value tests
- prune restating and duplicate cleanup and component tests
- prune restating and duplicate tests in homeboy-core src/daemon
- fold redundant staging, runner and resource tests; drop test-only cache wrapper
- prune restating and duplicate tests in component, config, context, control-plane and daemon
- prune restating and duplicate tests in homeboy-core cleanup modules
- prune restating and duplicate tests in artifact, broker auth, build, capacity and CI profile modules
- prune low-value top-level integration tests and orphan fixtures
- prune history comments, dead code and restating tests from agent_task_lifecycle

## [0.497.0] - 2026-11-24

### Added
- add /agent_task/local_execution policy to deny controller-local execution

### Changed
- prune runs/runner/status tests that restate implementation or guard retired surfaces
- prune restating and duplicate tests in deploy, rig, fuzz, error, paths, review and small crates
- prune retired cook flag migration shim, init guidance, and absence tests
- prune clap-restating tests and history comments in bench/fuzz/trace/infra
- prune tests that don't earn their place and the retired --ai-used-for flag
- prune serde-restating tests, dead review-form claims and test-only notify entry
- prune restating tests and retired compatibility from shared core modules
- prune observation/daemon tests that restate implementation and drop v1 daemon lease acceptance
- prune low-value git/worktree tests, dead destination guard, and history comments
- prune dead admission code, redundant tests and history comments in api_jobs/component/project
- prune redundant extension tests and history comments

## [0.496.7] - 2026-11-24

### Changed
- one guarded transition for the detached Cook handoff

## [0.496.6] - 2026-11-24

### Fixed
- link extension isolated_home_paths into Lab job HOME

## [0.496.5] - 2026-11-24

### Changed
- move local dispatch admission from the CLI into CookService
- one runner admission/readiness projection
- delete cook_progress.terminal_status as a Cook verdict source

## [0.496.4] - 2026-11-24

### Fixed
- return the complete review form from agent-task review

## [0.496.3] - 2026-11-24

### Fixed
- say Closes #N only when the Cook proved its task, otherwise Refs #N

## [0.496.2] - 2026-11-24

### Changed
- derive Cook admission phase instead of storing handoff.state

### Fixed
- keep runner SSH tunnels alive with ServerAlive probes
- start Cook gate-fix retries from the previous candidate

## [0.496.1] - 2026-11-24

### Changed
- delete tests that can never fail
- one transport selector and one file-transfer layer
- one extension-parity owner for execution and upgrade
- one Cook retry entry and one candidate-adoption entry
- delete dead metadata.cancellation_fence fallback
- delete the in-process continue_cook recovery path
- type CookRunState.status and own gate verdicts in one GateVerdict enum

## [0.496.0] - 2026-11-24

### Added
- reconcile Cook delivery against the task checklist

## [0.495.3] - 2026-11-24

### Changed
- derive provider_executions_consumed from provider_executions
- remove renaming re-exports that give one item two names

### Fixed
- count work a supervised command orphaned as owned descendant activity
- release superseded Homeboy candidates from the destination and account every Cook attempt

## [0.495.2] - 2026-11-23

### Changed
- use one guard and one write path for phase spans

## [0.495.1] - 2026-11-23

### Changed
- unify metric comparison ownership in engine primitives
- delete the agent_tasks re-export façade so each API has one import path

### Fixed
- derive the next issue Cook generation past the highest one already used
- finalize the Cook destination worktree at its terminal outcome
- require verified repro before opening ready PRs

## [0.495.0] - 2026-11-23

### Added
- gate phase spans and per-attempt Cook timeline in status

## [0.494.5] - 2026-11-23

### Fixed
- map cancelled runs to skipped in one place and reproject Cook-owned roots on attempt writes
- re-run a rate-limited provider once on the same route before it settles the task

## [0.494.4] - 2026-11-23

### Fixed
- Rework Cooks: snapshot the PR spec (incl. new comments), account delivered vs not-delivered, and never flip a draft to ready

## [0.494.3] - 2026-11-23

### Changed
- store the Cook cancellation fence once, on the Cook index

### Fixed
- reuse checkout base when the workspace has no origin remote

## [0.494.2] - 2026-11-23

### Fixed
- replace wall-clock flakes with deterministic probes
- isolate compare runs and fail closed on missing evaluation
- wait for starting owners during Cook handoff

## [0.494.1] - 2026-11-23

### Fixed
- resolve fresh remote base before admitting new work

## [0.494.0] - 2026-11-23

### Added
- attach bench compare gates with regression policies

### Changed
- consolidate scoped reconcile decisions and reporting

### Fixed
- preserve runtime isolation and synchronize signal fixtures
- diff rebased PR-rework candidates against their current merge-base with the target branch

## [0.493.1] - 2026-11-23

### Changed
- cover one-call recover of a gated candidate to a draft PR

### Fixed
- core reconciler cannot touch agent-task rows; drop proof's fleet sweep

## [0.493.0] - 2026-11-23

### Added
- add homeboy bench compare base-vs-head corpus A/B with run-owned lifecycle

### Changed
- consolidate local host telemetry in engine primitives
- use one process-table snapshot and descendant walk

## [0.492.3] - 2026-11-23

### Fixed
- consolidate run state: runs.status for agent-task rows has exactly one writer

## [0.492.2] - 2026-11-23

### Fixed
- make recover answer every diagnose suggestion and never fail silently

## [0.492.1] - 2026-11-23

### Changed
- stop writing duplicated terminal Cook run state
- derive stale_running on read instead of persisting a self-reinforcing latch

### Fixed
- report candidate_repo_path and an inspect command for Cook candidates
- Stable top-level Cook summary schema across status/watch/diagnose/notify, with why_no_pr
- surface inherited gate failures and retain base/head proof
- expose local pressure wait evidence and retry timing
- launch queued steps from the installed binary after an upgrade

## [0.492.0] - 2026-11-23

### Added
- accept checkout path or owner/repo for cook --repo and scope issue→PR rework to the issue's repo
- report base_behind_by when a Cook publishes on a stale base

### Changed
- Tell providers a pending Homeboy gate never makes a task incomplete

### Fixed
- pin local Cook gates to their slot CPU share and share base admission across worktrees
- resolve Lab-host placement locally and announce admission failures

## [0.491.1] - 2026-11-23

### Changed
- make SIGTERM graceful-exit test independent of foreground sleep

## [0.491.0] - 2026-11-23

### Added
- auto re-poll awaiting_ci and classify merged, closed and conflicting PRs

### Changed
- write gate_environment_unavailable everywhere
- delete CookMode
- Settle agent-task rows left running after their lifecycle ended

### Fixed
- resolve monorepo sub-component path inside gate worktrees
- classify gate setup failures as infrastructure; check focused cargo filters at admission
- record a typed cause for every silent nonzero exit
- converge daemon lifecycle before taking the Cook's shared admission guard

## [0.490.1] - 2026-11-22

### Changed
- dispatch wp-coding-agents dependency refresh on publish

### Fixed
- authenticate GitHub release resolution and surface HTTP status
- use cook component_cwd for unregistered monorepo packages in Lab gates

## [0.490.0] - 2026-11-22

### Added
- release dependency lock refresh chores as patches

### Fixed
- select full crate + workspace dependents for Rust production changes

## [0.489.1] - 2026-11-22

### Changed
- one Cook phase classifier
- settle continuation claims from the pass disposition

### Fixed
- don't double-count libtest failures in baseline records
- libtest slow-test warnings are not gate environment failures

## [0.489.0] - 2026-11-22

### Added
- support commit-marker breaking policy for GitHub edges

### Changed
- wait for terminal job before draining resumed watch
- batch runner extension installs and shorten restart waits
- promote background-prefetched release slots
- wait for durable job completion after client disconnect

### Fixed
- use control-plane wait for ledger inspection

## [0.488.13] - 2026-11-22

### Changed
- synchronize workflow completion notification assertions
- synchronize in-flight restart chaos steps

### Fixed
- reap failed startup launchers through their owned child handle
- renew recovery action leases during gate verification
- publish durable handoff before local capacity admission

## [0.488.12] - 2026-11-22

### Fixed
- make configured concurrency_limit the single runner capacity
- keep monorepo package paths in isolated gate registrations
- exclude libtest results from environment failure detection

## [0.488.11] - 2026-11-22

### Changed
- close the Cook status vocabulary

### Fixed
- admit gate-feedback Lab derived baselines

## [0.488.10] - 2026-11-22

### Fixed
- create checkout destination under the source's portable component id
- reconnect disconnected runners during admitted Cook waits
- settle cancellation of controller jobs whose worker is proven dead; provider_launch_lost

## [0.488.9] - 2026-11-22

### Fixed
- resolve checkout sources through ordered fallbacks

## [0.488.8] - 2026-11-22

### Fixed
- admit runner extension sync as convergence and report real convergence progress
- status recoverable reports whether recover has a step

## [0.488.7] - 2026-11-22

### Fixed
- settle lost accepted Lab handoffs on read-only typed ledger absence

## [0.488.6] - 2026-11-22

### Changed
- Skip live-owned runner execs in startup recovery and silence scheduling
- collapse execution entry into one explicit context

### Fixed
- verify controller-local tunnel after homeboy refresh

## [0.488.5] - 2026-11-21

### Fixed
- decode retry blockers and report pending execution

## [0.488.4] - 2026-11-21

### Changed
- compute a Cook's terminal outcome on read instead of storing it

### Fixed
- distinguish flaky gate failures from reproducible regressions

## [0.488.3] - 2026-11-21

### Fixed
- terminate verified pre-provider owners on cancellation
- daemon tick converges detached Lab handoffs and submits the Cook continuation

## [0.488.2] - 2026-11-21

### Changed
- Lab share cap: don't double-charge gates sent by a Cook running on the Lab
- Report PATH binary sync in bounded refresh and upgrade runner output

### Fixed
- adopt a finished daemon gate job's result instead of re-running it

## [0.488.1] - 2026-11-21

### Fixed
- route pending Cook feedback to revision attempts
- host-daemon stages gate files on its shared filesystem

## [0.488.0] - 2026-11-21

### Added
- show per-step and per-attempt timing for workflow instances

### Fixed
- resolve unregistered IDs from nested checkout manifests

## [0.487.1] - 2026-11-21

### Fixed
- host-daemon gates run the daemon's own pinned executable

## [0.487.0] - 2026-11-21

### Added
- record operator interventions and list them with runs interventions

### Changed
- cut repeated metadata serialization in publish.aggregate

### Fixed
- default category output is a bounded collection, so homeboy.retention stops failing on output size

## [0.486.0] - 2026-11-21

### Added
- split a Cook's usage into setup, agent, verify and finalize per attempt

## [0.485.1] - 2026-11-21

### Changed
- Lab capacity: equal-lane FIFO across controllers; charge runner jobs to owners
- Converge upgrade and runner refresh on the invoked and PATH homeboy

### Fixed
- co-located controllers admit through the host daemon
- treat a daemon-admitted gate job as the start fence when its controller died

## [0.485.0] - 2026-11-21

### Added
- a stall watchdog reports and settles workflow items whose run already settled

### Fixed
- a source edited mid-stream rebuilds the snapshot instead of failing as invalid input

## [0.484.3] - 2026-11-21

### Fixed
- GitHub network faults retry and never read as an invalid task_url

## [0.484.2] - 2026-11-21

### Changed
- hermetic commands read a quiet host load by default

## [0.484.1] - 2026-11-21

### Changed
- publish the host's dist-manifest.json from disk instead of re-downloading it
- make RunExecutionState the only owner of a Cook's phase

### Fixed
- scope stash blockers and parallelize cleanup probes
- status and capacity read the local gate registry without writing it

## [0.484.0] - 2026-11-21

### Added
- cross-controller waiter reservations, remote queue ETA, fanout priority, derived Lab budget

### Fixed
- report, bound and interrupt the client's admission wait; fence Lab gates at admission

## [0.483.1] - 2026-11-21

### Changed
- delete production-dead Cook/service/orchestration functions
- delete production-dead lifecycle functions

### Fixed
- a repro gate red on the candidate is never inherited from base

## [0.483.0] - 2026-11-21

### Added
- admit local gates through visible host-wide capacity queue

### Changed
- one BuildIdentity parser for version/commit compare

### Fixed
- wait for queued Cook reports before settling steps
- safely reclaim unrecorded worktrees and missing-path records
- expose admitted regate jobs and pre-gate failures
- regate gate-failed candidates and accept regate gate budgets

## [0.482.13] - 2026-11-21

### Changed
- one process-group terminator, liveness probe, and tree walker
- remove legacy Cook-state and session-store dual-read paths
- one argv flag lookup helper in args_util
- read GitHub releases only from the release catalog
- unobserved-readiness fixture uses a command preflight still refuses

### Fixed
- wait through retryable runner conditions during worktree provider lookup
- run nested review test locally when no Lab runner exists to wait for

## [0.482.12] - 2026-11-21

### Fixed
- stop github_release resolution at GitHub's 1000-release window

## [0.482.11] - 2026-11-21

### Fixed
- attribute candidate failures against the baseline
- a runner host's upgrade reports its stale host runner service

## [0.482.10] - 2026-11-21

### Fixed
- capacity reports the admission budget; Lab-required Cooks queue under pressure
- doctor reads daemon pressure and lists blocking checks with fixes
- status JSON reports the Cook's state and admission phase
- an admitted Cook waits through a Lab outage instead of spending recovery budget

## [0.482.9] - 2026-11-21

### Fixed
- diagnose reads recorded evidence instead of live probes

## [0.482.8] - 2026-11-21

### Changed
- one serialisable offload command type
- dispatch agent-task subcommands in one place
- one typed release-failure analysis for JSON and compact output
- collapse cancellation to one pipeline
- one workspace sync entry with options
- one builder for the run-locally fallback outcome

### Fixed
- simplify raw runner handling and stabilize gate tests

## [0.482.7] - 2026-11-21

### Fixed
- retry transient GitHub server faults in gh invocations
- diagnose names the recorded controller or gate failure, not the provider's stream tail
- report queue position, retry time and pressure for admission waits
- heartbeat baseline gate admission so live Cooks are not reconciled as dead

## [0.482.6] - 2026-11-21

### Fixed
- stop treating URL routes like /media as host evidence paths
- record a local dispatch pressure wait as durable Cook progress

## [0.482.5] - 2026-11-21

### Fixed
- end terminal.decision before dispatching the next attempt
- preserve completed verdicts when process-tree cleanup is incomplete

## [0.482.4] - 2026-11-20

### Fixed
- create candidate checkout worktrees and clarify SHA identities
- expose structured gate failures in status and diagnose

## [0.482.3] - 2026-11-20

### Changed
- split agent task gate implementation and inline tests
- split Cook orchestration into cohesive sibling modules
- split commands/agent_task/run.rs into cohesive modules
- fold Resume into the Recover action

## [0.482.2] - 2026-11-20

### Changed
- Persist every regate gate run and let regate supersede an interrupted start fence

## [0.482.1] - 2026-11-20

### Changed
- split status handlers, projections, and diagnostics
- count the base observation separately in the supervision re-gate test

### Fixed
- observe baseline gates before provider dispatch

## [0.482.0] - 2026-11-20

### Added
- priority lanes, owner share cap, and queue position for Lab admission

### Changed
- Let recover --regate replace verify commands and offer regate for incomplete candidates

### Fixed
- process-tree liveness for no-progress; re-gate supervision stops as infra
- reap queued runner jobs whose waiting owner is gone
- admit /dev pseudo-files in prompt diff headers

## [0.481.7] - 2026-11-20

### Changed
- collapse CookRunAction and remove the Promote control-plane action

## [0.481.6] - 2026-11-20

### Changed
- centralize continuation settlement observations
- centralize clock and SHA-256 helpers in engine primitives

## [0.481.5] - 2026-11-20

### Changed
- remove unused execution lifecycle contracts
- consolidate atomic file writes in engine primitives

### Fixed
- unify filesystem size walkers and free-space probes
- consolidate UTF-8-safe truncation and slug primitives
- unify reviewer URL host classification
- preserve terminal continuation delivery failures
- make replayed Lab transport events content-scoped
- retry unavailable Lab gate supervision receipts

## [0.481.4] - 2026-11-20

### Fixed
- compact only removable terminal rows instead of loading all history

## [0.481.3] - 2026-11-20

### Fixed
- admit the runner manifest preflight as convergence
- count when-skipped steps when refusing a --resume-from that runs nothing

## [0.481.2] - 2026-11-20

### Fixed
- an extension-only refresh failure is a named partial with its cause and recovery

## [0.481.1] - 2026-11-20

### Fixed
- refuse a --resume-from that would reuse every step and run nothing

## [0.481.0] - 2026-11-20

### Added
- announce a failed or restart-looping runner unit once and show its start error

## [0.480.1] - 2026-11-20

### Fixed
- a cook-batch child settled by a stop reads as cancelled, not refused
- a refresh paused only by host pressure has converged

## [0.480.0] - 2026-11-20

### Added
- a stopped chain notifies once through its run's notification route

### Changed
- route recover through a Recover control-plane action

### Fixed
- --resume-from satisfies required inputs from its source
- a stopping terminal settles every running step and item

## [0.479.4] - 2026-11-20

### Fixed
- a failed runner restart reports the unit's start error

## [0.479.3] - 2026-11-19

### Changed
- service repoint stops and starts around job adoption

### Fixed
- admission reconnects past an abandoned restart of the recorded lease
- the target binary performs its own service repoint
- persist Cook execution phase without overriding evidence verdicts

## [0.479.2] - 2026-11-19

### Fixed
- exact step usage, workflow overhead split, and runs show for workflow Cooks

## [0.479.1] - 2026-11-19

### Fixed
- keep job cgroups in their own unit so the runner restarts with live jobs
- centralize run liveness and recovery eligibility

## [0.479.0] - 2026-11-19

### Added
- attribute CPU per step and phase with runs show and runs profile

## [0.478.0] - 2026-11-19

### Added
- history --task-url reads attempt history from the run store
- start instances on watched ref changes with a debounce

## [0.477.0] - 2026-11-19

### Added
- report runner pressure and Homeboy-owned root sizes in status and runner doctor

### Changed
- persisted CookRunState (#18510) conflicts with #18511 read projections

### Fixed
- a superseded Cook step settles when its owner's mission is fenced

## [0.476.1] - 2026-11-19

### Changed
- make exec script and synced-workload tests hermetic

### Fixed
- classify runner-side losses as runner.* and never transport-retry validation or guard stops

## [0.476.0] - 2026-11-19

### Added
- idempotent Cook admission with --admission-key

### Changed
- persist CookRunState; write it only through replay-keyed transitions

## [0.475.0] - 2026-11-19

### Added
- workflow upgrade continues running instances on the current definition

## [0.474.16] - 2026-11-19

### Changed
- Cook read surfaces project CookRunState

### Fixed
- bind PHPUnit method failures to file-granular WordPress test units
- reclaim every per-attempt path on the daemon maintenance cadence

## [0.474.15] - 2026-11-19

### Fixed
- run every workflow step in its own kernel-enforced cgroup

## [0.474.14] - 2026-11-19

### Fixed
- restart waits for the replacement's startup recovery before judging re-adoption

## [0.474.13] - 2026-11-18

### Changed
- one CookRunState classifier; recover/regate/status eligibility as its projection

### Fixed
- a queued upgrade whose target is already installed completes as already current

## [0.474.12] - 2026-11-18

### Fixed
- name --regate when a failed gate decides replace_gates
- report a gate that printed nothing by its exit code and resource-guard verdict
- bound a job's pids.max in tasks, and enforce the process limit by sampled process count

## [0.474.11] - 2026-11-18

### Fixed
- settle cancellation for proven absent runner jobs

## [0.474.10] - 2026-11-18

### Fixed
- allow exact live-lease adoption despite stale freshness

## [0.474.9] - 2026-11-18

### Fixed
- classify request-shape skew from an older daemon as daemon.stale_capability
- negotiate resolve-only gate readiness with runner capabilities

## [0.474.8] - 2026-11-18

### Fixed
- correct removed-in versions and register phase 5 batch 1 removals

## [0.474.7] - 2026-11-18

### Changed
- fold resume and adopt into recover
- rolling npm/composer download cache and audit-free hydration installs

## [0.474.6] - 2026-11-18

### Changed
- create running fixtures atomically to avoid reconciliation races

## [0.474.5] - 2026-11-18

### Fixed
- resume queued staging safely after daemon restart

## [0.474.4] - 2026-11-18

### Changed
- delete promote and gate-feedback verbs

## [0.474.3] - 2026-11-18

### Fixed
- bound preserved untracked bytes and prune empty attempt dirs

## [0.474.2] - 2026-11-18

### Changed
- delete replay-provider-boundary, quarantine, and rearm verbs

## [0.474.1] - 2026-11-18

### Changed
- keep bounded per-pass health records instead of daemon-pass runs
- cache parsed metadata payloads by digest
- batch terminal-run retention deletes and add per-kind age floors

## [0.474.0] - 2026-11-18

### Added
- add daemon restart, which stops, starts and verifies re-adoption of in-flight work

## [0.473.10] - 2026-11-18

### Fixed
- wait through runner version skew in Lab gates and preserve the candidate

## [0.473.9] - 2026-11-18

### Fixed
- fail a step whose output exceeds the workflow output limit
- never supersede a prior upgrade whose owner is still running

## [0.473.8] - 2026-11-18

### Fixed
- start CLI-launched daemons in a delegated systemd scope so their jobs get cgroups
- chain SIGTERM/SIGINT handlers so process cleanup no longer steals daemon shutdown

## [0.473.7] - 2026-11-18

### Fixed
- dispatch --goal instead of the task URL prompt in cook
- Cook admission waits out a live upgrade instead of timing out
- publish a recorded green candidate whose producing runtime failed

## [0.473.6] - 2026-11-18

### Fixed
- remove pre-SQLite job-store leftovers from the daemon state directory
- recover relaunches an unmaterialized Cook from its recorded admission inputs

## [0.473.5] - 2026-11-18

### Changed
- bound shell release-wait loops so a dead test cannot orphan them

### Fixed
- reap detached self-spawned helpers instead of leaving zombies
- address the installed pathname after the running binary is replaced
- run every Lab job in its own kernel-enforced cgroup
- admit Homeboy refresh jobs outside bulk pressure admission

## [0.473.4] - 2026-11-18

### Fixed
- re-admit queued runner exec jobs with no child after daemon restart

## [0.473.3] - 2026-11-18

### Fixed
- keep Cook work on Lab gate transport failures and repair promisor hydration
- pass the configured pressure sample to spawned daemons
- renew a live worker's pre-spawn child reservation instead of reaping it
- keep queued Cook admissions daemon-owned when their step owner exits
- keep candidate subjects without a publication title

## [0.473.2] - 2026-11-18

### Fixed
- validate shared runner lib before dispatch
- accept provenance references across controller/runner release skew
- never place an auto Cook on the controller when Lab readiness refresh fails
- make prepared source cache publication atomic and non-fatal
- derive the RSS guard limit from host available memory
- bind __HOMEBOY_COOK_BASE_SHA__ when a Cook gate is re-run by hand
- resubmit refresh materialization lost to a replaced daemon
- reclaim finished attempt scratch on the daemon maintenance cadence
- name the recovery step's own failure cause when recover --wait exits nonzero

## [0.473.1] - 2026-11-18

### Fixed
- name new failing tests in differential review test summaries

## [0.473.0] - 2026-11-18

### Added
- refuse workflow cancel from inside a Cook attempt and record the caller's ancestry

### Fixed
- finish Cooks that end after their driver exits

## [0.472.0] - 2026-11-18

### Added
- record who cancelled a workflow and report a landed cancel as success

### Changed
- CookStatus names exactly the statuses Cook produces

## [0.471.4] - 2026-11-17

### Changed
- probe run state without resolving content-addressed payloads

## [0.471.3] - 2026-11-17

### Fixed
- settle a Cook run whose terminal lifecycle write has not landed

## [0.471.2] - 2026-11-17

### Changed
- make main green (Cook settle fixture, candidate ref, tunnel pid race)

### Fixed
- re-admit a Lab gate whose runner job expired before spawn
- report a daemon running a replaced executable instead of 'nothing to recover'

## [0.471.1] - 2026-11-17

### Changed
- list instances from their summary fields, not every retained body

## [0.471.0] - 2026-11-17

### Added
- versioned release dirs with atomic symlink flip for archive installs

### Changed
- settle a superseded Cook's owner through its lifecycle record

## [0.470.13] - 2026-11-17

### Changed
- fix runner service publication gate across controller platforms

### Fixed
- keep Lab handoff timeout test off real host load and report nextest timeouts
- publish form-less candidates with goal titles and adopt recovery

## [0.470.12] - 2026-11-17

### Fixed
- report an unanswered controller request's outcome as unknown
- queue ready Labs without runner selection
- report notification catalog load failures

## [0.470.11] - 2026-11-17

### Fixed
- renew a pre-spawn child reservation on worker progress so a slow store cannot expire a live gate
- measure job retention on the maintenance tick, not every write

## [0.470.10] - 2026-11-17

### Changed
- make checkout-less release-tag tests offline and deterministic

### Fixed
- admit terminal dirty workspaces for preservation only after their run's terminal state is projected

## [0.470.9] - 2026-11-17

### Changed
- faster --outdated selection on SSH targets (batched manifest probe + concurrent probes)

### Fixed
- keep a rebased Cook HEAD as a merge-shaped candidate instead of refusing it

## [0.470.8] - 2026-11-17

### Fixed
- ship the gate-feedback candidate to the runner with the retry

## [0.470.7] - 2026-11-17

### Fixed
- close replaced session forwards and contain temporary tunnels
- reduce duplicate verification and expose bash timing classes
- monorepo root with no root registration is not ambiguous

## [0.470.6] - 2026-11-17

### Fixed
- derive the --task-url prompt on the Lab controller of a queued Cook
- refresh WordPress FPM opcache inline after archive swap
- retry Cook recovery when no provider candidate exists
- retry stalled gate hydration within the shared deadline
- release restart recovery lock before transport I/O
- preserve terminal cook candidates before reclaiming scratch

## [0.470.5] - 2026-11-17

### Fixed
- a daemon-local child waits for its identity while its daemon lives

## [0.470.4] - 2026-11-17

### Fixed
- derive Cook run statuses from lifecycle outcomes
- resend an idempotent request whose connection dropped before a response
- preserve timestamps across isolated gate workspaces

## [0.470.3] - 2026-11-17

### Changed
- run state is described by two types, stored and projected

### Fixed
- judge each check by its latest run, not a run a later run superseded

## [0.470.2] - 2026-11-17

### Fixed
- re-run a liveness stall once before it settles the task

## [0.470.1] - 2026-11-17

### Fixed
- a Cook that loses a destination claim follows the live owner
- treat spellings of one repository as the same shared-asset owner

## [0.470.0] - 2026-11-17

### Added
- expose per-gate resource costs in agent-task hotspots

### Fixed
- publish in the same recovery once replacement gates make the Cook publishable

## [0.469.8] - 2026-11-17

### Fixed
- carry pinned Cook base to primary and replay runner workspaces
- keep runtime-promotion-deferred Cooks queued when their launcher exits
- follow repository PR templates in Cook bodies
- take the PR-title rule from component release policy
- retry the declared-base preflight only while the remote is unreachable

## [0.469.7] - 2026-11-17

### Fixed
- derive the --task-url prompt wherever a Cook is prepared
- re-run a failed gate once and record a recovered failure as flaky
- strip terminal escapes and links from published gate output

## [0.469.6] - 2026-11-17

### Changed
- Remove the one-time per-runner unit migration

## [0.469.5] - 2026-11-17

### Changed
- unify Cook recovery command rendering

### Fixed
- name verify-file gates and link their output in PR bodies

## [0.469.4] - 2026-11-17

### Fixed
- count step timeouts from spawn, let light steps skip Lab capacity
- restart an idle daemon whose platform trust broke and relaunch the Cook
- resume controller-scratch apply passes and bound removal by the pass deadline
- defer replacement gate fences until command start
- use resolved component identity for worktree handles
- expose Lab provider phases and Cook wall-time hotspots

## [0.469.3] - 2026-11-17

### Changed
- Keep the job store unlocked while daemon freshness hydrates linked runs

### Fixed
- probe the Playwright CLI instead of reporting it missing unprobed
- carry recovered retry baselines to Lab and detach in-use candidate branches
- a superseded Cook step follows its owner and settles with its outcome

## [0.469.2] - 2026-11-17

### Changed
- Stop pausing the gate wait budget while the runner daemon is unreachable

## [0.469.1] - 2026-11-17

### Fixed
- acquire durable candidate before gate-feedback admission

## [0.469.0] - 2026-11-17

### Added
- --human summary output; status names live gate waits

### Fixed
- share one host daemon per machine
- allow admitted recovery steps to target terminal runs

## [0.468.8] - 2026-11-16

### Changed
- build homeboy-lab-runner tests on macOS

## [0.468.7] - 2026-11-16

### Changed
- one run-state type, held once on the lifecycle record

### Fixed
- classify controller/runner build skew as runner.version_skew and refuse it before dispatch
- a step with no wait spawns even when its linked run is terminal
- refuse duplicate machine registrations at connect

## [0.468.6] - 2026-11-16

### Fixed
- refresh busy runners in place instead of deferring

## [0.468.5] - 2026-11-16

### Fixed
- retry transport failures across a real outage window
- resolve PR refs without using workspace handles as directories
- stop gate runtime probe treating shell keywords and arithmetic as executables

## [0.468.4] - 2026-11-16

### Fixed
- retry transient declared-base Git preflight failures in place
- name the refused gate on an incomplete-draft publication

## [0.468.3] - 2026-11-16

### Fixed
- read a settled Cook's outcome from its selected attempt

## [0.468.2] - 2026-11-16

### Fixed
- a concurrently terminalized Cook effect completes idempotently
- carry verified Cook baseline evidence to the runner child

## [0.468.1] - 2026-11-16

### Changed
- Cook preview: stop running gate toolchain preflight on the Lab

### Fixed
- finalize exhausted gate-failed drafts through shared engine

## [0.468.0] - 2026-11-16

### Added
- pipeline foreach items with per_item admission

### Changed
- Cook operations lease through the control-plane outbox; delete the operation claim ledger

### Fixed
- admit the synced derived baseline for Lab gate-feedback retries
- expose terminal outcome and recoverability in status
- recover admits steps as daemon jobs and returns promptly

## [0.467.0] - 2026-11-16

### Added
- show Cook time in PR AI disclosure

## [0.466.15] - 2026-11-16

### Fixed
- end the contribution chain at a source attempt without a candidate

## [0.466.14] - 2026-11-16

### Fixed
- admit local Cook dispatches by measured pressure
- keep the retry budget in terminal continuations so detached attempts get gate-feedback retries
- rank recorded promotion failures above hydrated streams

## [0.466.13] - 2026-11-16

### Fixed
- recover successful Lab providers after continuation failure
- preserve service ownership and allowlist spawned environment
- give reserved gates durable slots and disjoint CPU slices
- honor live destination marker owners at Cook admission

## [0.466.12] - 2026-11-16

### Fixed
- surface and bound runner-eligibility waits on Cook execution steps
- retry gate receipt downloads and cache ssh -G loopback probes
- restart the controller daemon onto the submitting CLI's build
- attribute inherited vitest/jest failures to the base

## [0.466.11] - 2026-11-16

### Fixed
- preserve terminal continuation causes and runner-side hydration
- always restart the daemon after refresh-homeboy

## [0.466.10] - 2026-11-16

### Fixed
- retire merged destinations and yield to live owners
- recover attempts stranded on removed runners

## [0.466.9] - 2026-11-16

### Fixed
- refresh daemons in place without waiting for idle
- expose typed Cook terminal outcomes

## [0.466.8] - 2026-11-16

### Fixed
- retain collectible results and recover lost jobs

## [0.466.7] - 2026-11-16

### Fixed
- settle a failed Cook foreach item without waiting on its run record
- admit Cook-derived gate-feedback baselines at the candidate

## [0.466.6] - 2026-11-16

### Fixed
- cache dependency hydration by lockfile and toolchain
- exclude successful materialization calls from rerun counts
- exclude successor execution from scheduling time
- rank the recorded blocker above stream text in diagnose

## [0.466.5] - 2026-11-16

### Changed
- record the interrupted observer as the run's local owner
- publish form-less gate-green drafts through normal finalization

### Fixed
- rearm promotion refusals before candidate apply
- preserve Cook worker custody across daemon restarts

## [0.466.4] - 2026-11-16

### Fixed
- stop suggesting blocked Cook recovery

## [0.466.3] - 2026-11-16

### Fixed
- count a quiet focused cargo gate's tests from cargo's summaries
- retain gate failure tails and termination signals

## [0.466.2] - 2026-11-16

### Fixed
- resume gate-feedback retries from clean-at-base candidates
- a failed promotion gate restores the destination it built in

## [0.466.1] - 2026-11-16

### Fixed
- pressure-refused execution steps wait in the daemon admission queue
- recover stranded Lab staging-dispatch jobs after a restart

## [0.466.0] - 2026-11-16

### Added
- record post:deploy hook outcomes on the component result

### Fixed
- preserve step exit status across restarts
- acknowledge superseded terminal-cook intents instead of colliding with the attempt fence

## [0.465.20] - 2026-11-16

### Fixed
- stamp a received blob as just used so a concurrent prune cannot evict it before assembly

## [0.465.19] - 2026-11-15

### Fixed
- wait through a lost runner transport at admission instead of failing the Cook
- resume re-adopted steps after a daemon restart (revert #18177)
- decide compatibility from schema and Lab contract, not build identity

## [0.465.18] - 2026-11-15

### Changed
- expect the fail-closed unknown-exit message for a killed execution step

## [0.465.17] - 2026-11-15

### Fixed
- bound recovery evidence collection and resume cleanup
- continue workspace prune after completed authority releases

## [0.465.16] - 2026-11-15

### Fixed
- fail steps with unknown child exit status
- reserve CPU capacity for direct gate jobs

## [0.465.15] - 2026-11-15

### Fixed
- resume the Lab workspace prune across automatic retention passes

## [0.465.14] - 2026-11-15

### Changed
- move controller job supervision into daemon/controller_supervisor.rs

### Fixed
- re-base a Cook on its PR's current head when the PR moved
- keep failing test ids in review test gate evidence

## [0.465.13] - 2026-11-15

### Changed
- move the serve loop into daemon/serve.rs, split by phase

### Fixed
- share step slots by owner

## [0.465.12] - 2026-11-15

### Fixed
- queue pinned runners under Lab capacity pressure
- refetch a blob that went bad between plan and commit
- select among equally ready Lab runners instead of refusing

## [0.465.11] - 2026-11-15

### Fixed
- require capacity permits for workflow step programs
- promote gate feedback onto a destination clean at its base

## [0.465.10] - 2026-11-15

### Changed
- move the HTTP router into daemon/router.rs with one route shape

## [0.465.9] - 2026-11-15

### Changed
- Settle runner exec children that exited between daemons

### Fixed
- an unmaterialized Cook plans a runnable relaunch instead of a retry recover refuses

## [0.465.8] - 2026-11-15

### Changed
- the job store alone decides which jobs a daemon answers for

### Fixed
- name the retry command when a lineage's retries are all terminal
- materialize subdirectory-component gates at the repository root
- recover --regate refuses a never-materialized Cook by name

## [0.465.7] - 2026-11-15

### Fixed
- preserve terminal Cook candidates without publication titles
- one draining state; a busy stale daemon is left to replace itself

## [0.465.6] - 2026-11-15

### Changed
- resolve component once per dependency walk

## [0.465.5] - 2026-11-15

### Changed
- run an admitted runner exec through its own worker module

### Fixed
- the executing daemon queues pressure-refused exec and gate jobs

## [0.465.4] - 2026-11-15

### Fixed
- keep the candidate ref when a Cook has no publication title

## [0.465.3] - 2026-11-15

### Fixed
- diagnose daemon and configured binary build skew
- report Lab pressure as typed capacity refusal
- nested Homeboy in a daemon child runs the daemon's build, not the controller's dispatch-time binary
- link incomplete drafts to their issue and report the failed outcome cause
- show only held reservations with RFC 3339 ETA

## [0.465.2] - 2026-11-15

### Changed
- drop the v0.445.4 empty-owner-lock liveness probe

### Fixed
- record actual delivery and preserve retry routes
- author human-facing candidates with publication identity
- spawn the verified daemon child command

## [0.465.1] - 2026-11-14

### Fixed
- refuse ownerless unmaterialized Cook retries
- a submitted controller job starts through the serving lease
- an unpinned Cook refused by a busy Lab waits on the Lab runner instead of failing into recovery backoff

## [0.465.0] - 2026-11-14

### Added
- pin each concurrent step to its own CPU slice

## [0.464.17] - 2026-11-14

### Changed
- Delete multi-daemon compensation; make cross-controller restarts admission-safe (#18063 part 2)

### Fixed
- a restated Pi output gets the same correction turn as a first answer
- wait through pressure in the Lab readiness preflight like gate execution

## [0.464.16] - 2026-11-14

### Fixed
- run Homeboy children from the daemon's own build
- keep the failure cause when the compact report trims to budget

## [0.464.15] - 2026-11-14

### Fixed
- the recovery planner alone decides an incomplete-review Cook's step
- keep a gate admission refusal's transient verdict through the public error

## [0.464.14] - 2026-11-14

### Fixed
- count only open PRs when resolving an issue's linked PRs

## [0.464.13] - 2026-11-14

### Fixed
- preflight publication validates the draft recover publishes
- plan no continuation that candidate admission refuses

## [0.464.12] - 2026-11-14

### Fixed
- materialize recipe attempts orphaned before lifecycle reservation

## [0.464.11] - 2026-11-14

### Changed
- one process-wide heap releaser instead of a daemon-only malloc_trim

## [0.464.10] - 2026-11-13

### Changed
- Run one runner daemon per host, shared by every controller

## [0.464.9] - 2026-11-13

### Changed
- global mimalloc allocator (idle daemons hold 5x more RSS)

### Fixed
- normalize review evidence summaries

## [0.464.8] - 2026-11-13

### Fixed
- wait through a transient gate refusal at submission

## [0.464.7] - 2026-11-13

### Changed
- one global allocator that returns freed memory, replacing per-tick malloc_trim

## [0.464.6] - 2026-11-13

### Fixed
- allow dependency lockfile changes through review lint
- make the runner reservation host-wide across controller daemons

## [0.464.5] - 2026-11-13

### Fixed
- retrying the newest attempt continues its lineage without --force
- project a Cook's recovery step from the Cook, not the attempt read

## [0.464.4] - 2026-11-13

### Changed
- offline gh fake answers the closing-PR query with an empty URL list

## [0.464.3] - 2026-11-13

### Fixed
- gate feedback names files relative to the checkout, not the destination path

## [0.464.2] - 2026-11-13

### Fixed
- re-admitting a failed workflow retries it instead of returning it
- an issue's PR is one GitHub links to close it, not one that mentions it

## [0.464.1] - 2026-11-13

### Fixed
- seed the recovery index from the real index so add -A keeps its stat cache

## [0.464.0] - 2026-11-13

### Added
- disposable Windows x64 KVM environment provider

### Fixed
- redirect operators are not commands in gate executable inference

## [0.463.2] - 2026-11-13

### Changed
- exec the Linux execution supervisor instead of keeping a forked caller clone
- workflow ab: fail closed off-Lab, fetch published commits on the runner, add --prepare

## [0.463.1] - 2026-11-13

### Fixed
- declare the conventional PR title rule in the review form schema

## [0.463.0] - 2026-11-13

### Added
- add durable measurement-window reservations

### Fixed
- a no-change retry builds on the unchanged target HEAD
- a resume to another worktree names where the candidate is applied

## [0.462.1] - 2026-11-13

### Fixed
- compare a task PR's repository against the resolved repository, not the cwd

## [0.462.0] - 2026-11-13

### Added
- reject gates whose executable is missing from the gate environment at admission

### Fixed
- record one dependency hydration phase per cook gate walk
- recover re-measures a recorded filesystem-reserve shortfall
- status, diagnose and the verdict name the step recover performs
- a task PR in another repository does not set the Cook's base
- a Cook without a review form recovers as its incomplete draft
- agent evidence keeps its summary when its URL is local
- a single-branch clone tracks the branch it publishes

## [0.461.1] - 2026-11-13

### Fixed
- prevent reconciliation races and fail fast on serving failure

## [0.461.0] - 2026-11-13

### Added
- typed runner environment for placement

### Fixed
- retire idle controller-scoped runner service daemons

## [0.460.1] - 2026-11-13

### Changed
- record only slow or failed passes
- explicit retry of a Cook ID reserves from its latest attempt

### Fixed
- Lab admission waits out an in-place daemon restart
- reserve a keyed admission again after an unconsumed release

## [0.460.0] - 2026-11-12

### Added
- record the command result's status as the invocation outcome
- status, diagnose and run summaries name where a Cook executes

### Fixed
- an admission renewal gap never cancels an accepted runner job
- repair the tunnel when describe loses a previously healthy connection

## [0.459.2] - 2026-11-12

### Changed
- delete the unused control-plane action claim API

## [0.459.1] - 2026-11-12

### Changed
- a tag left without a release dispatches its recovery

### Fixed
- recover and diagnose agree on orphaned queued Cooks before runner selection
- resend an unanswered /exec by its submission key instead of deferring the gate
- decode reservation expiry as a typed retryable pre-spawn failure
- Cook PR bodies carry evidence, labelled gates and a full AI disclosure
- default diagnostics and connections to the sole remote runner
- keep terminal history out of the live job mirror
- retry of a Cook mission or superseded attempt targets the latest attempt

## [0.459.0] - 2026-11-12

### Added
- a chain's next pass runs its edited definition

## [0.458.54] - 2026-11-12

### Added
- an unpublished Cook leaves its review form on its task issue

### Fixed
- a staged merge candidate publishes as that merge

## [0.458.53] - 2026-11-12

### Fixed
- an agent's incomplete verdict is the root cause of an unfinished Cook
- the stale-run watchdog protects every controller startup phase

## [0.458.52] - 2026-11-12

### Fixed
- a repro that did not run on base names its cause instead of passing

## [0.458.51] - 2026-11-12

### Fixed
- green adopted gates supersede gates_deferred and finalize

## [0.458.50] - 2026-11-12

### Changed
- detached extension sync asserts the full source revision

### Fixed
- private Git indexes live in the repository's Git directory, not the shared tmpfs
- --resume-from carries the source's inputs so an edited next_pass chain continues

## [0.458.49] - 2026-11-12

### Fixed
- a retry's candidate supersedes the earlier attempt's candidate at the destination HEAD

## [0.458.48] - 2026-11-12

### Changed
- prune provider, route, recipe, and observation tests (slice D)

### Fixed
- global --output always writes the JSON result for artifact get

## [0.458.47] - 2026-11-12

### Changed
- staging-failure status asserts the terminal phase

### Fixed
- gate output reaches logs, evidence, and diagnose
- artifact retrieval uses --to/-o so global --output stays the JSON result
- environment gate failures stop with the candidate preserved

## [0.458.46] - 2026-11-12

### Fixed
- publish a destination that already holds the commit

## [0.458.45] - 2026-11-12

### Fixed
- record full resolved source commit SHAs
- materialize keeps HEAD on base so gate-feedback retry stays admissible

## [0.458.44] - 2026-11-12

### Fixed
- an upgrade replaces a daemon whose live steps the successor re-adopts

## [0.458.43] - 2026-11-12

### Fixed
- recognize Homeboy's own staged promotion in the destination
- cancelling an attempt no longer fences the whole mission

## [0.458.42] - 2026-11-12

### Fixed
- every gh call targets the checkout's origin, not a fork's parent

## [0.458.41] - 2026-11-12

### Fixed
- every local client request follows the serving lease across a restart
- return freed heap and stop copying workflow state into every progress event

## [0.458.40] - 2026-11-12

### Changed
- prune workspace, baseline, and adoption tests (slice C)

### Fixed
- a verified unchanged attempt owes no patch and retries with its incomplete reason
- prioritize terminal staging failures in status
- diagnose and recover agree on queued Lab retries waiting for admission
- distinguish installed build versions from checkout versions

## [0.458.39] - 2026-11-12

### Fixed
- bound daemon serve exit after SIGTERM and replace stale service-managed daemons

## [0.458.38] - 2026-11-12

### Fixed
- a terminal pass settles the continuations it drove inline

## [0.458.37] - 2026-11-12

### Changed
- prune publication and promotion tests to distinct behaviors

## [0.458.36] - 2026-11-12

### Changed
- keep one receipt-classification test for #17841

### Fixed
- wait through daemon restarts using restart lifecycle budgets

## [0.458.35] - 2026-11-12

### Fixed
- candidates keep the merges they carry
- harvest Lab candidates after controller store-lock loss; recover takes over dead claims

## [0.458.34] - 2026-11-11

### Changed
- Delete deferred cleanup: await cancelled providers

## [0.458.33] - 2026-11-11

### Fixed
- held draft titles name the change, not the Cook id

## [0.458.32] - 2026-11-11

### Fixed
- request routing no longer rewrites the durable job store

## [0.458.31] - 2026-11-11

### Fixed
- rebase non-terminal lifecycle conflicts with bounded retries
- the provider environment carries evidence locations, not directory manifests
- Lab gates wait through a transient execute refusal

## [0.458.30] - 2026-11-11

### Fixed
- an unbound dispatch intent re-stages instead of failing closed
- a re-cook sets aside a cancelled Cook's staged candidate

## [0.458.29] - 2026-11-11

### Changed
- publishing a staged candidate leaves the destination clean
- Stop a timed-out provider at the scheduler deadline so its candidate is harvested

### Fixed
- retry terminal gates missing receipt streams
- apply project components in dependency order
- a changed controller or runner environment lifts the no-progress block
- reclaim artifacts automatically only from Homeboy-created worktrees
- name the cause behind a generic error message in Display and command results
- count bound Lab receipts across release skew; name skew only when binding fails

## [0.458.28] - 2026-11-11

### Changed
- deterministic model provenance from the run record

### Fixed
- reuse a gate input snapshot published by a concurrent admission
- hydrate the dependency roots baseline gates name

## [0.458.27] - 2026-11-11

### Fixed
- apply pending feedback with a provider attempt on the same candidate

## [0.458.26] - 2026-11-11

### Changed
- prune Cook recover/retry/resume tests to one per behavior

## [0.458.25] - 2026-11-11

### Fixed
- resume the Pi session to correct an invalid review form

## [0.458.24] - 2026-11-11

### Changed
- Retry a transient issue-timeline lookup instead of rejecting the task URL
- Publish an invalid-form draft in the agent's own words, without passing-gate logs

## [0.458.23] - 2026-11-11

### Fixed
- preserve Pi agent directory for detached admission
- diagnose missing materialized cwd at daemon admission

## [0.458.22] - 2026-11-11

### Changed
- stateless manual finalize-pr; delete manual-finalization bookkeeping

## [0.458.21] - 2026-11-11

### Changed
- Treat a submitted Lab staging job as the execution owner, not zero execution
- Pass Cook destinations to retries and to successors of a terminal owner

## [0.458.20] - 2026-11-11

### Changed
- Report why a Cook launch exited before its first attempt

## [0.458.19] - 2026-11-11

### Changed
- Settle exact cancellation when the staging controller job already settled
- Name the blockers when an upgrade refuses at extension preflight
- Admit reconcile --apply as local control

### Fixed
- align Cook outcomes across discovery and observations

## [0.458.18] - 2026-11-11

### Changed
- Publish a gated inherited-failure candidate as a draft

## [0.458.17] - 2026-11-11

### Changed
- publish the gated tree via commit-tree
- Keep persisted-run-artifacts cleanup evidence bounded

## [0.458.16] - 2026-11-11

### Changed
- report manifestless extension directories instead of refusing
- Cook start survives a daemon handoff and names its transport failure
- settle runs whose staging controller job already settled

## [0.458.15] - 2026-11-11

### Changed
- cook-batch: per-child prompts with --issue-prompt-file

## [0.458.14] - 2026-11-11

### Changed
- agent-task status: name the task's state in the summary headline
- Decode recipes that record a review-form lineage (regression from #17814)

## [0.458.13] - 2026-11-11

### Fixed
- skip unrelated legacy recipes when scanning for an attempt
- refuse cross-source clobbering of shared extension assets

## [0.458.12] - 2026-11-10

### Changed
- Resolve registry-only components inside an isolated gate HOME
- Publish a green Cook candidate on its gated base (#17675 S4)

## [0.458.11] - 2026-11-10

### Changed
- Daemon lifecycle callers wait for a live lock holder instead of failing
- delete review-form-only follow-up machinery
- Rebase stale lifecycle commits over concurrent progress instead of failing the run

### Fixed
- persist writer diagnostics and batch maintenance writes
- align an existing-PR destination from its ignored stale local head to the verified PR head
- a next_pass chain records why it ended
- catch-up publishes a candidate verified on an existing PR head on its branch

## [0.458.10] - 2026-11-10

### Changed
- refresh-homeboy reports a deferred daemon swap as queued/deferred, not succeeded
- retry of an unmaterialized Cook's own attempt id is not refused toward itself
- Transient infrastructure failures before provider start wait instead of consuming the Cook retry budget

## [0.458.9] - 2026-11-10

### Changed
- Observation-store writers queue instead of failing after 10s

### Fixed
- accept candidates whose parent is behind the recorded task base
- accept dispatch baseline rebinding and Lab placement as the same retry plan
- tolerate newer step-row fields; drop gh --slurp dependency

## [0.458.8] - 2026-11-10

### Fixed
- a base-conflict blocker publishes its gate-green candidate as a draft

## [0.458.7] - 2026-11-10

### Changed
- Lab gate admission queues instead of deferring the candidate

## [0.458.6] - 2026-11-10

### Changed
- an existing-PR attempt starts from the remote PR head
- an interrupted local Cook owner diagnoses as a recoverable failure
- Hot-path store reads cost live work, not history
- a stale daemon yields workflows at step boundaries and the replacement adopts them

### Fixed
- restore #17747, #17748, #17750 and #17757 reverted by #17763

## [0.458.5] - 2026-11-10

### Changed
- a next pass that cannot be admitted fails the instance with its reason
- Queued Cooks wait through transient substrate refusals
- Gate environment provisions declared extensions

## [0.458.4] - 2026-11-10

### Changed
- Diagnose workflow cook items by their Cook id
- agent-task recover returns once the retry is admitted

### Fixed
- queue --placement auto Cooks for Lab admission instead of running locally

## [0.458.3] - 2026-11-10

### Changed
- CLI invocation ledger and homeboy runs friction

### Fixed
- type controller/runner version skew and report staged refresh as staged
- accept redaction-clean --gate-env on detached admission and recommend it
- carry iteration and previous through --resume-from
- skip dot-prefixed update scratch dirs in discovery and clean failed clones

## [0.458.2] - 2026-11-10

### Changed
- publish gated candidates as drafts when the review form fails
- a draining or replaced daemon runs no maintenance passes

### Fixed
- resolve component-scoped tag for --version on checkout-less components

## [0.458.1] - 2026-11-10

### Changed
- a cook key templated to an array repeats the flag

### Fixed
- create gate baseline checkouts under the artifact root
- gate pressure admission on avg60 and expose limits
- refuse auto placement when Lab capacity is blocked

## [0.458.0] - 2026-11-10

### Added
- --gate-input ships caller-local data to gates on any placement

### Fixed
- build shared workspace dependencies once per deploy
- name the review-form blocker when publication is withheld

## [0.457.2] - 2026-11-09

### Fixed
- notification transport aliases, task-url default prompt, recover re-admits unmaterialized Cooks

## [0.457.1] - 2026-11-09

### Fixed
- accepted inherited failures no longer block publishing a declared-green Cook
- report never-started children and roll up children on the parent wf id
- gate-green candidate missing a review form requests only the form; fresh attempts start from a clean base
- wait out transient gate admission refusals and name the reasons
- record observer interruption as recoverable failure
- bind promotion recovery to persisted candidate attempt
- surface incomplete review recovery and report all missing review-form flags

## [0.457.0] - 2026-11-09

### Added
- homeboy workflow ab — byte-identical A/B parity at two refs

### Fixed
- queue admissions during a drain for the replacement; daemon plan names drain holders
- unobserved runner readiness waits in the queue; one readiness projection for list/status/admission

## [0.456.0] - 2026-11-09

### Added
- removed commands return a structured command.removed error naming the replacement
- keep the full error chain and failing envelope as a run artifact

## [0.455.3] - 2026-11-09

### Fixed
- child processes keep the caller's PATH order; bench records the resolved node

## [0.455.2] - 2026-11-09

### Changed
- isolate playwright mapping test from ambient PLAYWRIGHT_BROWSERS_PATH
- pending-admission probe reads only live rows (daemon re-read the whole run history every second)

### Fixed
- name admission refusal reasons, report accepts_jobs in runner status, requeue capacity-only refusals

## [0.455.1] - 2026-11-09

### Changed
- Declare playwright-browsers and add --gate-file
- Report typed non-zero results as command summaries

### Fixed
- Fix fleet reconciliation of live controller-owned runs
- treat a Lab retry without a runner PID as stalled
- publish redacted I/O and lock diagnostics on workflow/step job errors
- classify Homeboy setup errors as gate infrastructure failures
- bound a stale daemon to the work it owns so it replaces itself

## [0.455.0] - 2026-11-09

### Added
- add Cook --repro gates that must fail on base and pass on the candidate

## [0.454.3] - 2026-11-09

### Changed
- cook candidate

## [0.454.2] - 2026-11-09

### Fixed
- job liveness from its own progress; observation deadlines are retryable, not ownership blockers

## [0.454.1] - 2026-11-09

### Changed
- restored candidate resume reuses its exact-tree gate pass

## [0.454.0] - 2026-11-09

### Added
- pressure-aware admission and bounded disk inventory
- reuse gate verdicts by candidate tree, command and environment

### Fixed
- stop the cadence skip write from reading the job store while holding the SQLite writer
- one Cook recovery planner, no repeated non-progressing steps, bounded recover/retry, Cook-targeted retry
- auto Cook fails closed with lab_unavailable instead of resolving local
- bind cached health freshness to the live lease
- gate-green candidates survive finalization (review timeout, base conflict, remediation scope)

## [0.453.0] - 2026-11-09

### Added
- load-aware Lab admission with FIFO step slots and owned child reaping

### Fixed
- Lab gate infrastructure failures are gate_environment_unavailable, never gate_failed
- replace a live-but-unresponsive runner daemon instead of looping on established_then_health_failed

## [0.452.0] - 2026-11-09

### Added
- add candidate checkout and accept listed ids in runs artifact get

### Fixed
- enforce Cook destination ownership and snapshot staged candidates before reset

## [0.451.0] - 2026-11-09

### Added
- re-gate an existing candidate without provider work

### Changed
- assert the current --repo inference help line

### Fixed
- validate and derive --to-worktree before admission
- consume operator feedback at the shared provider dispatch boundary
- stage a refreshed build until the daemon can restart onto it
- serve /health from a cached freshness snapshot and give controller health probes a load-tolerant budget

## [0.450.0] - 2026-11-08

### Added
- resolve cook --repo from owner/repo, a checkout path, or issue URLs
- record workflow step spans and split provider time into model, tool and gate phases

### Changed
- keep Cook preview CLI tests offline with a stub gh

## [0.449.6] - 2026-11-08

### Changed
- verify workflow Cooks survive daemon stop and restart

## [0.449.5] - 2026-11-08

### Fixed
- keep timed-out edits as a recoverable candidate and heartbeat on progress
- enforce conventional titles on every Cook PR title source
- compare operator gate failures against the verified base
- publish the completed producer despite later review-form-only attempts
- authenticate GitHub API checks via gh and show rate-limit reset as RFC 3339
- classify unexecuted gates as gate_environment_unavailable with the first error line

## [0.449.4] - 2026-11-08

### Changed
- initialize observation stores once per process and slow idle polling loops

## [0.449.3] - 2026-11-08

### Changed
- resolve an issue URL to its open PR or a fresh branch

### Fixed
- accept zero-success foreach joins

## [0.449.2] - 2026-11-08

### Changed
- Cook gates: declare required host tools and secrets
- Agent tasks: record the cancelling process on the run record

## [0.449.1] - 2026-11-08

### Changed
- git pr merge-when-green: merge an exact reviewed head once checks are green
- re-measure supersession when the dry run fails
- Add native bounded workflow next passes

### Fixed
- keep a stale busy daemon serving, report it, and make drain opt-in
- publish gated Cook candidates when review forms are unavailable

## [0.449.0] - 2026-11-08

### Added
- skip PR comment publication for stale heads and closed PRs

### Changed
- Serialize the strict observation-store test against HomeGuard's home lock

### Fixed
- link sibling component extensions into isolated gate HOME

## [0.448.2] - 2026-11-08

### Fixed
- page the release catalog past drafts so authenticated upgrades find releases

## [0.448.1] - 2026-11-08

### Fixed
- render pr-comment failures as mention-safe markdown

## [0.448.0] - 2026-11-08

### Added
- expose the applied Cook candidate as refs/homeboy/candidates/<cook>

### Fixed
- operator projection papercuts in status, capacity, gate refusals and review-form PR bodies

## [0.447.9] - 2026-11-08

### Fixed
- deepen shallow Lab sources at admission, plan it read-only in preview

## [0.447.8] - 2026-11-08

### Fixed
- rebase a gated candidate onto an advanced base and re-run its gates before publishing
- keep transport context in Lab JSON decode errors and bound mismatch paths

## [0.447.7] - 2026-11-08

### Fixed
- let recover replace gates for a gates_deferred Cook and supervise resumed gates

## [0.447.6] - 2026-11-08

### Fixed
- project an in-flight Cook continuation instead of 'publication not attempted'
- resolve component checkouts before gate preflight and give materialization IO errors context
- skip ignored dependency dirs in gate snapshots and name refused paths
- authenticate and status-check upgrade GitHub API requests

## [0.447.5] - 2026-11-08

### Changed
- pass an explicit Cook base for the remote-less cleanliness fixture

### Fixed
- keep a Cook pass reclaimable until it reports a terminal outcome

## [0.447.4] - 2026-11-08

### Fixed
- keep controller tool caches out of provider runtime staging

## [0.447.3] - 2026-11-08

### Fixed
- re-admit recipe-owned Cook retries on their recorded Lab runner
- Fix Cook validation ordering before destination and base resolution
- dirty remote-git extensions materialize from the controller snapshot

## [0.447.2] - 2026-11-08

### Changed
- runtime sidecar and bench helpers emit JSON through homeboy instead of python

### Fixed
- enforce version-target release-owned guard in review lint
- one passing verdict for recovery step selection and the publication guard
- release a terminal run's orphaned env-inheriting processes
- publish green candidates with proven inherited gate failures

## [0.447.1] - 2026-11-07

### Changed
- give the unrecoverable-source fixture its own workspace identity

### Fixed
- Fix Cook base resolution and recover legacy main fallbacks

## [0.447.0] - 2026-11-07

### Added
- owned, TTL-leased scratch for agent verification work

### Fixed
- deferred Lab Cook attempts resume with their runner placement

## [0.446.22] - 2026-11-07

### Fixed
- require conventional commit Cook PR titles
- queued Cook admissions start and keep the on-demand daemon

## [0.446.21] - 2026-11-07

### Fixed
- accept git-sync checkout names as Homeboy ownership proof
- finalized existing-candidate status reads one durable scope

## [0.446.20] - 2026-11-07

### Changed
- Never close Cook PRs; quarantine publication drift as draft
- Keep runner materialization staging on workspace storage
- Pin Cook component lint gates to the recorded base commit
- Give the removed-worktree Cook fixture its manifest identity

### Fixed
- warm-cache publication contention no longer discards a gate verdict

## [0.446.19] - 2026-11-07

### Fixed
- status and recover resolve a Cook to the same current attempt
- reclaim old Homeboy-named Lab checkouts that have no workspace metadata

## [0.446.18] - 2026-11-07

### Changed
- Converge Lab attempts on authoritative terminal state

### Fixed
- attach-path reports every attached component; no arbitrary singular id
- record a failing cadence durably and surface it in status
- Fix Cook classification for incomplete reviews without patches
- give every stalled Cook state one recovery step that makes progress
- retire recoverable candidates on Cook cancellation
- show a cadence's last instance outcome in the list

## [0.446.17] - 2026-11-07

### Fixed
- treat an identity-less task-worktree manifest as malformed

## [0.446.16] - 2026-11-07

### Changed
- Remove redundant second-root isolation tests and fix formatting

## [0.446.15] - 2026-11-07

### Changed
- fence ambient data roots under hermetic test isolation and fix every escape
- fold daemon start into ensure-running; drop binary_sha256 staleness

## [0.446.14] - 2026-11-06

### Changed
- Recover runs with proven inherited failures without rerunning gates

### Fixed
- Fix routing to live v1 daemons after binary upgrades

## [0.446.13] - 2026-11-06

### Fixed
- skip non-git component roots and name the inventory failure cause

## [0.446.12] - 2026-11-06

### Changed
- one finalize-and-record tail for auto and recovered Cooks
- Keep concurrent cooks from blocking config reads

## [0.446.11] - 2026-11-06

### Changed
- store-explicit Cook PR finalization engine

## [0.446.10] - 2026-11-06

### Changed
- one Cook finalization option builder (17472)

## [0.446.9] - 2026-11-06

### Changed
- Report stalled gate dependency setup as unavailable after one warm retry

## [0.446.8] - 2026-11-06

### Changed
- delete the uncalled fleet Lab handoff scan
- Let Cook target dotted repository names consistently
- Allow publication with proven inherited gate failures

## [0.446.7] - 2026-11-06

### Changed
- Preserve PRs when publication binding reads fail

## [0.446.6] - 2026-11-06

### Changed
- Allow declared download auth during isolated gate setup

## [0.446.5] - 2026-11-06

### Changed
- one detached entry admitted like every other Lab run
- one detached staging submit and drop the identity retry-hint wrapper

### Fixed
- make the hermetic test runner isolate host state so the suite passes on Lab hosts

## [0.446.4] - 2026-11-06

### Changed
- Share declared package download caches across isolated gate dependency setup
- delete seven ambient lifecycle_ops twins
- delete the AgentTaskLifecycleStore::from_current_environment alias

## [0.446.3] - 2026-11-06

### Changed
- Restore runner-hosted execution context for Lab Cook gates

### Fixed
- attach lock-free store evidence to a busy read-only ledger open

## [0.446.2] - 2026-11-06

### Changed
- startup recovers its dead predecessor; daemon recover is the only recovery verb

### Fixed
- stop startup observation as soon as the serve child exits

## [0.446.1] - 2026-11-06

### Changed
- Reattach disconnected Lab Cooks to their existing runner jobs

## [0.446.0] - 2026-11-06

### Added
- fold workflow instance readers into runs

### Changed
- the owner lock records its holder; delete process-candidate scanning
- Keep in-flight runner watches attached to their accepting daemon

### Fixed
- Fix daemon lease upgrade compatibility and gate cleanup race
- cleanup keeps a never-moved task branch's worktree for its owner
- wait out control-plane outages on the Cook watch path

## [0.445.11] - 2026-11-06

### Changed
- remove the timing races behind four #17410 flakes; write termination.json atomically

## [0.445.10] - 2026-11-06

### Changed
- Retain workflow instance history by age instead of job-store budget
- one process per daemon; delete the supervisor
- fold agent-task list/active into runs list --kind agent-task

### Fixed
- derive the retry action only for records that project it
- Fix Cook incomplete drafts after later attempt failures
- never cancel a running Lab gate because observation lost transport
- Fix Cook destination HEAD contaminating origin base tracking refs

## [0.445.9] - 2026-11-05

### Changed
- serve owns its own lifetime; the supervisor only waits
- the group-SIGKILL chaos daemon stays in its launcher's private group
- serve Cook artifacts and evidence from lifecycle readers

## [0.445.8] - 2026-11-05

### Changed
- make the mixed-route deadline test deterministic
- Preserve transient Lab admission probe failures and retry bounded observations

## [0.445.7] - 2026-11-05

### Changed
- move agent-task logs to runs logs

## [0.445.6] - 2026-11-05

### Changed
- Reuse slow but healthy persisted runner tunnels instead of replacing them
- Keep Lab gate jobs alive when the controller loses its daemon transport
- fold proof and dossier into evidence flags

### Fixed
- Cook base capture pins only the base onto the frozen attempt plan
- bound the connection-worker drain at shutdown
- detect a replaced binary on every platform
- never compete with a service-managed controller daemon

## [0.445.5] - 2026-11-05

### Fixed
- avoid component rediscovery when publishing Cook candidates
- probe rotation routes with their provider_config

## [0.445.4] - 2026-11-05

### Fixed
- retry daemon polls whose request was dropped
- Fix incomplete-draft Cook flag access after partial move

## [0.445.3] - 2026-11-05

### Fixed
- scope monorepo lint gates to changed components

## [0.445.2] - 2026-11-04

### Fixed
- create a worktree from --head without a task URL

## [0.445.1] - 2026-11-04

### Changed
- Give chaos-test settle waits a 120s deadline

### Fixed
- Fix workflow test module formatting

## [0.445.0] - 2026-11-04

### Added
- resume instances by reusing unchanged succeeded steps

### Changed
- Add workflow rejection decisions and feedback-driven branching

## [0.444.20] - 2026-11-03

### Fixed
- preserve closing relationships when Cook updates an existing PR

## [0.444.19] - 2026-11-03

### Changed
- gate PRs on their own result, drop the base-commit rerun
- Simplify Discord notifications to three lines with clickable links

## [0.444.18] - 2026-11-03

### Changed
- cap live-daemon tests in a nextest group so the full suite stops starving them

### Fixed
- Fix stale daemon secret resolution

## [0.444.17] - 2026-11-03

### Changed
- build the CI candidate binary with the dev profile
- let the main source-cache build finish instead of cancelling on each release push

### Fixed
- restore one run per runner execution and one provider span per attempt

## [0.444.16] - 2026-11-03

### Changed
- seed the candidate source cache from main so PRs restore it
- pin homeboy-action v2.25.6 so PR builds restore the main source cache
- Attribute runner execution time and summarize cohort coverage

### Fixed
- Fix validation dependency hygiene for monorepo components
- accept executable mode tags in receipt manifest validation

## [0.444.15] - 2026-11-02

### Fixed
- Fix Node dependency reuse and honor Cook’s hydration opt-out

## [0.444.14] - 2026-11-02

### Changed
- Prevent gate commands from inheriting runner-job identity
- Isolate test gates from the operator store; fail closed on ambient store resolution

### Fixed
- resolve active scope from admitted Cook workspace bindings
- re-evaluate stale scratch recovery during cleanup apply
- Fix Cook cancellation during live promotion verification

## [0.444.13] - 2026-11-02

### Fixed
- Fix scope-less controller adoption at daemon startup
- preserve untracked scratch work and ignore disposable output

## [0.444.12] - 2026-11-02

### Changed
- Allow pre-provider Cook recovery with corrected verification gates

### Fixed
- scope Cook's component lint gate to the candidate's changes

## [0.444.11] - 2026-11-02

### Changed
- Run gate toolchain preflight before Cook preview and batch admission

## [0.444.10] - 2026-11-02

### Changed
- time every provider execution and allow cohort coverage in runs hotspots (#17292 slice 1)

### Fixed
- drop transport configuration rejections instead of dead-lettering
- recover scope-less controller jobs blocking workflow cadences
- share the installed Rust toolchain into isolated gate homes instead of copying it

## [0.444.9] - 2026-11-02

### Fixed
- derive doctor version compatibility from Lab admission

## [0.444.8] - 2026-11-02

### Changed
- Reclaim finalized released controller scratch without a retention window

### Fixed
- keep extension output and ANSI escapes out of --report=pr-comment

## [0.444.7] - 2026-11-02

### Changed
- Isolate runner staging records per stage and reclaim terminal stages
- Lead cook terminal notifications with the work

### Fixed
- publish a verified candidate before forking a replacement on recover
- bound fleet-reconcile idempotency keys and summarize item failures
- materialize the prepared base through the shared tracking-ref fetch

## [0.444.6] - 2026-11-02

### Fixed
- keep warm Cargo cache seeding off the gate's critical path
- Fix follow-up publication after a branch PR merges

## [0.444.5] - 2026-11-02

### Changed
- Key the build cache on build inputs only, so deploy lookups hit stored packages

## [0.444.4] - 2026-11-02

### Changed
- Fetch pinned extension commits sparsely using full SHAs

## [0.444.3] - 2026-11-02

### Changed
- delete the failed-job inline artifact-bytes mirror

### Fixed
- Fix runner release prefetch to stage managed upgrade slots
- Fix failed update fetches being cached as no update

## [0.444.2] - 2026-11-02

### Changed
- Report a protected-job daemon replacement as a pending restart, not a failed upgrade

### Fixed
- release the shared admission guard at durable job handoff
- inherit the source component's baseline for files moved between components
- derive Cook gates for nested components from the repository root

## [0.444.1] - 2026-11-02

### Fixed
- supersede exact unpublished candidates before re-cook
- declare the nodejs build cache where builds read it; keep dependency failure output

## [0.444.0] - 2026-11-02

### Added
- publish fork-first from per-host owner policy

### Changed
- Prefetch from the daemon's own update verdict, not the shared cache
- delete the unused async progress vocabulary and unbuilt runtime_contract docs
- delete the unsatisfiable attached-tool capability layer

### Fixed
- concurrent blob prunes no longer fail materialization
- resolve npm workspace roots for member dependency hydration and release
- recover reports the concrete cause of a failed retry; actionable unattributed-changes error

## [0.443.6] - 2026-11-02

### Changed
- keep rustc incremental state out of the shared warm cache
- one streamed, verified Lab artifact download
- delete durable fanout readiness cache and generated fanout context

### Fixed
- refuse retrying a Lab-required run onto the controller
- restore green main — local SSH stdin redirect and stale test fixtures

## [0.443.5] - 2026-11-02

### Changed
- Fetch the release catalog once per upgrade and check its HTTP status
- keep the tail of provider output when dependency hydration fails
- Lab file transfer is SSH only; delete daemon /files/*
- Delete dead pinned runtime-identity contract

### Fixed
- revalidate before acquisition and overlap extension refresh
- resolve a registered component to the runner snapshot it runs in
- revert Lab exec cwd projection from #17197
- recover unreceipted staging intents by re-staging, not failing ambiguous
- execute rig staging in materialized workspace

## [0.443.4] - 2026-11-02

### Changed
- Share release slots across upgrades, runners, and daemon prefetch

### Fixed
- Fix Cook readmission against stale remote-tracking bases

## [0.443.3] - 2026-11-02

### Changed
- Make the built-in Pi provider typed and remove provider extra metadata

## [0.443.2] - 2026-11-02

### Changed
- Avoid duplicate controller upgrade compatibility preflights

### Fixed
- ignore hydrated dependency Git metadata during harvest
- gate setup hydrates only the root and descendant roots a gate names

## [0.443.1] - 2026-11-01

### Changed
- Preserve Git-tracked files through snapshot sync excludes

## [0.443.0] - 2026-11-01

### Added
- content-keyed package cache shared by build, deploy and release
- exact-ref --outdated selection from remote state with receipt-scoped checks

### Changed
- Collapse provider command runners and remove dead resolved-tool output

## [0.442.0] - 2026-11-01

### Added
- name the component in release commits when components share a repo

### Changed
- Reuse persisted runner transport for daemon requests and cancellation

## [0.441.1] - 2026-11-01

### Changed
- Delete discovery diagnostics and the extension/component default-backend policy

### Fixed
- match gate setup ignore rules against checkout-relative paths

## [0.441.0] - 2026-11-01

### Added
- allow disposable up pipelines on Lab runners

### Changed
- Prefetch runner releases over the daemon transport when connected
- Refresh independent extension units concurrently in update_all

### Fixed
- Lab gate hydration and command share one deadline

## [0.440.3] - 2026-11-01

### Changed
- Collapse the provider dispatchability and readiness entry-point twins

### Fixed
- don't plan lockfile-required adapter installs without a declared lockfile
- a Lab gate that never executed is Unavailable, not a red gate

## [0.440.2] - 2026-11-01

### Changed
- Shallow sparse clone for extracted extension refreshes

## [0.440.1] - 2026-11-01

### Changed
- Reuse gate Rust toolchains across lockfile changes
- Delete the provider extension/runtime identity fields for built-in Pi

### Fixed
- Fix default-only dependency hydration in descendant directories
- a Lab gate that rewrites tracked files returns a typed failed receipt

## [0.440.0] - 2026-11-01

### Added
- add --ref to install-for-component

### Changed
- retire the one-time daemon-generations move
- Delete dead provider behavior contracts for built-in Pi
- Record Pi model and tool durations in outcome metadata
- stale-runner advice says runner connect; drop refresh-homeboy --source/--target-dir
- give the healthy declared-base resolve a load-tolerant budget
- Keep the shared Cargo target warm across release lockfile bumps
- Use shared grouped extension sweep during upgrades
- publish to homeboy-action over SSH with a scoped deploy key

### Fixed
- materialize --ref as a full tree so builds can read sibling paths
- run component lint self-checks alongside extensions
- add source_url to the update_entry test fixture
- stop recovery on an incomplete review form whatever the gate status
- include local packages in exact-ref sparse checkouts
- fail required-but-unavailable Lab placement before provider admission
- name real readiness cause and keep interrupted candidate transfers recoverable
- name the legacy-layout jobs that block runner migration
- Fix lint changed-since baselines for moved components

## [0.439.9] - 2026-11-01

### Changed
- Remove unused provider-account secrets and dependency-failure patterns
- Remove provider-declared runner readiness and source contracts

### Fixed
- ignore the submitting caller context when matching Cook retry plans

## [0.439.8] - 2026-11-01

### Changed
- Remove provider-declared Lab runtime component workspaces

### Fixed
- Fix stale-daemon recovery to recommend accepted release tags

## [0.439.7] - 2026-11-01

### Changed
- Delete provider-declared credential, config and runtime-tool readiness layers

## [0.439.6] - 2026-11-01

### Changed
- Stop Lab runner promotion waiting on controller generation pins
- Use Lab contract versions for workspace materialization compatibility

## [0.439.5] - 2026-11-01

### Changed
- delete the dead provider readiness_invocation contract
- derive candidate lifecycle from the projection state
- use app-token v3 client-id, author publishes as homeboy-ci, drop the dead major-tag hook
- Remove obsolete extension agent-runtime discovery
- develop the action in action/ and publish releases to homeboy-action

## [0.439.4] - 2026-11-01

### Changed
- one promotion resumability predicate without the gate_deferred alias

## [0.439.3] - 2026-11-01

### Changed
- Judge Lab daemon compatibility by contract version, not build identity; upgrade no longer waits for live jobs
- install artifacts through one path and one remote script

### Fixed
- preserve oversized pre-execution failure causes

## [0.439.2] - 2026-11-01

### Changed
- record per-phase timings in deploy results and allow status lines in non-TTY CI
- build --ref in place at HEAD; one sparse checkout per repo+sha

### Fixed
- prefer applicable extension runners during hydration
- keep extension and desktop releases published and off GitHub latest

## [0.439.1] - 2026-11-01

### Changed
- Delete the dead agent-runtimes, runtime-agent-ci and agent-task-contracts extension trees
- upgrade --upgrade-runner uses connect's binary convergence
- classify candidates only from the canonical projection
- multiplex ssh, scp, and rsync over one homeboy-owned master

### Fixed
- apply the pre-1.0 major→minor downgrade to path-resolved components

## [0.439.0] - 2026-11-01

### Added
- runner connect brings the runner binary to the controller's release

### Changed
- root the reusable workflows, pin CI to the monorepo, add desktop CI and releases

### Fixed
- pass component settings and path to dependency hydration

## [0.438.3] - 2026-10-31

### Fixed
- resume the built-in Pi session once for omitted required outputs

## [0.438.2] - 2026-10-31

### Changed
- update fixtures for deleted CLI aliases and validated public artifact URLs
- Verify refreshed gate daemons against the admitting build identity, not the lease id

### Fixed
- package from the release commit so provenance names the tagged commit
- a leaseless state dir does not own another daemon's leased jobs

## [0.438.1] - 2026-10-31

### Changed
- Delete agent-runtime packages, runtime materializer and Lab provider preflight
- scope core away from extensions/ and desktop/, move extension CI to the root
- identify a workspace by HEAD and its content tree (S7c, #16303)
- use canonical diagnostic fields after alias removal

### Fixed
- drop candidate base diagnostics removed by S7c
- status ignores another scope's jobs before its state dir has a lease

## [0.438.0] - 2026-10-31

### Added
- resolve extensions from nested extension roots

### Changed
- Remove homeboy tunnel and its crate (net production Rust: −8,455 lines)
- Delete readers that reconstruct pre-field persisted records
- Delete renamed CLI flag and JSON field aliases

### Fixed
- sparsely clone URL sources for install update and repair
- configure per-component GitHub Latest ownership
- keep repository identity for project-attached components
- diagnose Lab candidate tree mismatches by path

## [0.437.4] - 2026-10-31

### Changed
- Delete fallbacks for runners and daemons older than the controller
- Simplify the review form and the PR AI signature
- one runner-daemons state dir per runner and controller
- Delete homeboy file (net production line change: -2,281)
- Make Pi a built-in provider; delete extension executor discovery and non-Pi execution paths

## [0.437.3] - 2026-10-31

### Changed
- carry the typed candidate on Cook delivery
- Remove dead code flagged by the compiler
- placement, status and doctor reach the runner through ensure_transport

## [0.437.2] - 2026-10-31

### Changed
- Delete the self upgrade-admission bootstrap (net production: -329 lines)

## [0.437.1] - 2026-10-31

### Changed
- one transport function for observation and job-log reconnects
- Remove immutable Cook runtime store (net production Rust: -4,011 lines)
- delete the daemon generation store and its status surface
- select Cook promotion by the immutable candidate
- controller_runtime: current binary owns every record

### Fixed
- Fix Cook admission for repositories with nested Homeboy components

## [0.437.0] - 2026-10-31

### Added
- restart the runner daemon in place instead of rotating a generation

### Changed
- Spawn Pi directly from Rust using the existing supervisor
- route runner jobs by the one current session and extract restart safety from the generation store

## [0.436.10] - 2026-10-31

### Changed
- Add direct-only component change detection and JSON reasons

## [0.436.9] - 2026-10-30

### Changed
- source upgrade command only builds since #16694
- fix two red main tests from #16718 and environment-sensitive defaults

### Fixed
- Fix immutable refresh slot reuse and preserve failure causes
- refuse version downgrades without explicit override
- Fix derived-generation regression test worktree isolation
- treat runner daemon build identity drift as ineligible at admission
- scope daemon startup recovery to its own controller scope

## [0.436.8] - 2026-10-30

### Changed
- build Apple Silicon on macos-15 ahead of the macos-14 retirement
- update fixtures that relied on patch artifacts after S5
- lab-runner: every runner upgrades through the managed slot

### Fixed
- hydrate each dependency selection root once
- verify retained evidence outside the generation registry lock

## [0.436.7] - 2026-10-30

### Changed
- make candidate_sha the only has-changes signal
- status reports the persisted retirement verdict instead of re-verifying evidence
- prove a release candidate once; collapse replacement checkpoints

## [0.436.6] - 2026-10-30

### Fixed
- retire generations whose retained run has no runner identity metadata
- leave Cook terminal announcements to Cook in the completion backstop

## [0.436.5] - 2026-10-30

### Changed
- batch retained generation evidence reads, check local blockers first

### Fixed
- resolve externalized promotion reports in every reader

## [0.436.4] - 2026-10-30

### Changed
- lab-runner: refresh installs released binaries only
- delete detached upgrade and other dead upgrade code
- Add monorepo changed-component detection for deploy matrices

### Fixed
- apply lint and test scope excludes and nested boundaries

## [0.436.3] - 2026-10-30

### Fixed
- read externalized promotion reports through the resolving reader

## [0.436.2] - 2026-10-30

### Fixed
- report the failed Git ancestry check when refresh falls back to GitHub provenance

## [0.436.1] - 2026-10-30

### Changed
- lab-runner: collapse refresh/upgrade wrapper chains and duplicate helpers

## [0.436.0] - 2026-10-30

### Added
- defer full verification to required PR CI checks

### Fixed
- runner exec jobs survive a runner daemon restart
- converge immutable runner slots and bound failure diagnostics

## [0.435.8] - 2026-10-30

### Changed
- restart the controller daemon in place instead of draining live work

### Fixed
- release dropped resource collectors' RSS registration and sampler
- name the I/O cause in bounded refresh-homeboy errors

## [0.435.7] - 2026-10-30

### Fixed
- unblock release — externalize oversized run metadata, resolve remote-only worktree bases

## [0.435.6] - 2026-10-30

### Changed
- share git fixture helpers through homeboy-test-support
- render Cook preview admission from the shared admission decision

## [0.435.5] - 2026-10-30

### Fixed
- lock metadata payloads on a sidecar, never the SQLite database inode

## [0.435.4] - 2026-10-30

### Fixed
- resolve checkout-less monorepo component releases

## [0.435.3] - 2026-10-30

### Fixed
- preserve Lab gate non-execution diagnostics
- resume verification of infrastructure-deferred Cook candidates

## [0.435.2] - 2026-10-30

### Fixed
- hydrate nested component dependency roots and diagnose missing Composer tools
- validate subdirectory components against owning repository

## [0.435.1] - 2026-10-30

### Fixed
- stage workspace root npm lockfile in component release commits
- resolve nested cook components to enclosing repository
- only binary replacement drains Cook generation pins
- validate re-entered retry preparation against the recipe-bound plan

## [0.435.0] - 2026-10-30

### Added
- rank phase hotspots by exclusive self time

## [0.434.35] - 2026-10-30

### Changed
- skip reinstall and setup for unchanged linked sources
- read runner extension compatibility from the inventory
- Anchor fetched commits in the runner history cache

## [0.434.34] - 2026-10-30

### Changed
- Bound run metadata and reclaim externalized Cook payloads

## [0.434.33] - 2026-10-29

### Changed
- Overlap runner release acquisition with controller upgrade and record phase timings
- Skip unchanged extracted extension refreshes during upgrade

## [0.434.32] - 2026-10-29

### Changed
- Skip runner extension installs already at the requested revision

### Fixed
- reattach the daemon when observation starts after a tunnel drop

## [0.434.31] - 2026-10-29

### Changed
- replace iterate and command gates with self-admitting instances

### Fixed
- scope offline daemon status to its own lease in a shared ledger

## [0.434.30] - 2026-10-29

### Changed
- Clone ref-pinned sources without history blobs

## [0.434.29] - 2026-10-29

### Changed
- Reuse durable verified-base gate results across Cook promotions

## [0.434.28] - 2026-10-29

### Changed
- Keep a clean moved-base rebase's gate proof instead of re-running every gate

## [0.434.27] - 2026-10-28

### Fixed
- Fix Cook retry identity, preparation failure finalization, and acknowledgements

## [0.434.26] - 2026-10-28

### Changed
- Name the cause when an upgrade fails
- Settle workflow Cook items from terminal observations and name drain blockers

## [0.434.25] - 2026-10-28

### Changed
- Record the admitted component on Cook mission and attempt rows
- Report a regressed runs hotspots verdict as the command's failure cause

## [0.434.24] - 2026-10-28

### Changed
- Keep the run's Cargo artifacts when publishing them to the warm cache
- Drop activity from the read-only CLI lock test

## [0.434.23] - 2026-10-28

### Changed
- Remove homeboy activity
- Optimize Cargo cache publication and fix lease-release race

## [0.434.22] - 2026-10-28

### Changed
- Skip the per-gate Lab readiness handoff during promotion
- Stop respawning terminal-continuation workers while a Cook driver is alive

## [0.434.21] - 2026-10-28

### Fixed
- Fix Cook --wait hanging after run settlement

## [0.434.20] - 2026-10-28

### Changed
- Make homeboy upgrade drain only the controller
- Admit Lab runners by contract version and capabilities, not exact build

### Fixed
- Fix retirement of draining generations with proven-stopped daemons

## [0.434.19] - 2026-10-28

### Changed
- Lab-runner test workloads end themselves once their temp dir is gone

### Fixed
- resolve shared-repository checkouts to their most specific registration
- escape markup openers in review-form prose instead of refusing a verified candidate

## [0.434.18] - 2026-10-28

### Changed
- Stop appending 'run homeboy upgrade' to every failure summary

## [0.434.17] - 2026-10-28

### Changed
- Recover terminal runner-exec rows that legacy rows and the child's own lease hid
- Refuse upgrades immediately when live work would block admission

## [0.434.16] - 2026-10-28

### Changed
- Add a regression verdict and current/previous selectors to runs hotspots
- Record each Lab command as one runner execution run

## [0.434.15] - 2026-10-28

### Changed
- Read retirement evidence from a busy admitting endpoint

## [0.434.14] - 2026-10-28

### Changed
- Settle Cook run rows and the cook span to the latest terminal outcome

### Fixed
- skip git-ignored children when hydrating gate dependency roots

## [0.434.13] - 2026-10-27

### Changed
- Add per-version reliability to runs hotspots
- Verify a stopped generation's evidence through the admitting endpoint
- Reuse the status identity probe as proof of the runner's Homeboy runtime

## [0.434.12] - 2026-10-27

### Changed
- Wake the daemon listener on connections instead of sleeping

## [0.434.11] - 2026-10-27

### Changed
- Retire the runner_exists continuation provider method
- Stop calling live contracts legacy

## [0.434.10] - 2026-10-27

### Changed
- Expect retained patch evidence in five candidate harvest tests
- Reject provider artifacts outside the executor root

## [0.434.9] - 2026-10-27

### Changed
- Retire the repo-local gate executor
- Expect retained patch evidence in the remapped Lab cook harvest test

## [0.434.8] - 2026-10-27

### Changed
- Re-arm a Cook continuation only when its outcome changed
- Publish follow-up candidates verified on branch-only history instead of replaying them onto the base

## [0.434.7] - 2026-10-27

### Changed
- Keep a detached Cook's --cwd checkout through replay

## [0.434.6] - 2026-10-27

### Changed
- Retire the node_script gate execution alias
- Read Lab patch apply input as a change artifact only

## [0.434.5] - 2026-10-27

### Changed
- Inline the remaining homeboy refresh planner

## [0.434.4] - 2026-10-27

### Changed
- Collapse unused cook_recipe store twins
- Assert the retained patch for a persisted timeout candidate

## [0.434.3] - 2026-10-26

### Changed
- Make the four release-blocking cook and orchestration tests deterministic
- Collapse unused lifecycle failure, runner-exec, and Lab offload twins

## [0.434.2] - 2026-10-26

### Changed
- Finalize a Cook's run rows only at its terminal disposition

## [0.434.1] - 2026-10-26

### Changed
- Retry a Cook-owned attempt through its Cook dispatch
- Bind the injected Cook lint gate to the Cook's placement
- Collapse unused lifecycle_ops twins
- rig up: materialize a component at a ref locally, including a PR URL

## [0.434.0] - 2026-10-26

### Added
- publish PRs as a repo-scoped GitHub App and record the requester

## [0.433.46] - 2026-10-26

### Changed
- Reuse runner identity across Lab gate rounds, admission and promotion

## [0.433.45] - 2026-10-26

### Changed
- cover agent-committed gate-feedback candidates

## [0.433.44] - 2026-10-26

### Changed
- Collapse lifecycle_store observation-store twins
- Validate only argv notification transports at entry
- Collapse notify outbox, controller runtime, catalog and inventory root twins

## [0.433.43] - 2026-10-26

### Changed
- Collapse homeboy-lab-runner root twins

## [0.433.42] - 2026-10-26

### Changed
- Record whole-Cook duration as a cook phase span
- Isolate lab-runner admission tests from the controller drain ledger
- Record who cancelled a runner job
- Name failure causes at the control plane and recover involuntarily cancelled Cooks
- Collapse config CRUD root twins

## [0.433.41] - 2026-10-26

### Changed
- Reject undeclared notification transports at entry; prune expired dead letters
- Collapse single-use homeboy-paths root twins
- Promote a gate-feedback candidate over its staged baseline instead of failing 'destination HEAD moved'

## [0.433.40] - 2026-10-26

### Changed
- Break sidecar exports over to manifest declarations
- Probe runner Homeboy identity once per Lab staging

## [0.433.39] - 2026-10-26

### Changed
- Run format scripts through the canonical extension runner; derive formatting findings from lint.findings
- End a Cook continuation whose publication is refused instead of re-running its gates

## [0.433.38] - 2026-10-26

### Changed
- Return eligibility reasons from boundary test probes

## [0.433.37] - 2026-10-26

### Changed
- Bound runner eligibility waits with backoff and refusal reasons

## [0.433.36] - 2026-10-26

### Changed
- Retry a pre-execution failure that consumed no provider execution, and name a refused retry's reason
- Publish a candidate-recoverable Cook whose own green gates are bound to its candidate
- Identify a Cook candidate by its tree so a hand commit of it still runs gates

### Fixed
- let cook gate sync reuse source-evidenced dependency siblings and surface materialization failure evidence

## [0.433.35] - 2026-10-25

### Changed
- Reuse the status observation's runner identity during Lab handoff

## [0.433.34] - 2026-10-25

### Changed
- Count a mission's attempt spans in its coverage

## [0.433.33] - 2026-10-25

### Changed
- Lift the replacement-gate fence when gates return so a finished run is not treated as interrupted
- Let a supplied review form publish a verified candidate whose agent form is malformed
- Make the structured-sidecar registry the only env export table

## [0.433.32] - 2026-10-25

### Changed
- Harvested candidate commit satisfies Cook's required patch artifact
- Delete the Cook runtime pin so recover continues Cooks recorded by older Homeboy builds

## [0.433.31] - 2026-10-25

### Changed
- Report an upgrade's durable status when another owner finished it

## [0.433.30] - 2026-10-25

### Changed
- Accept verified runner mirrors during generation retirement
- Delete the unreachable legacy placement backfill on retry

## [0.433.29] - 2026-10-25

### Changed
- Fit a Lab Cook's phase reports in the per-run timing budget
- Replace Lab snapshot staging with content-addressed blob transfer

## [0.433.28] - 2026-10-25

### Changed
- Read upgrade admission from the indexed active set and its referenced records

## [0.433.27] - 2026-10-25

### Changed
- Lab materialization: stream the commit archive without macOS metadata members and surface runner errors
- Make CandidateRecoverable the one recoverable run state; delete PartialRecoverable (#15718 step 5)

## [0.433.26] - 2026-10-25

### Changed
- Lab staging: classify the runner git cache in two processes and throttle durable cancellation reads
- Lab materialization: two runner calls per stage (plan, commit) replace the probe/transfer round-trips

## [0.433.25] - 2026-10-25

### Changed
- Give follow-up baseline tests their own artifact root; delete the root-less test wrapper

## [0.433.24] - 2026-10-25

### Changed
- Bind run timing at execution entries; span post-terminal recovery, destination gates and finalization
- Walk each Lab workspace root once and reuse its manifest for metadata
- Read active agent-task discovery from the indexed active set

## [0.433.23] - 2026-10-24

### Changed
- SnapshotGit installs .git without a throwaway checkout and verifies in the overlay command
- Delete agent-task latest; walk list --latest as a bounded keyset page

## [0.433.22] - 2026-10-24

### Changed
- Stop the macOS child-guard cleanup once no owned process is alive
- Make an agent-task aggregate's status an AgentTaskRunState; delete AgentTaskAggregateStatus (#15718 step 5)

## [0.433.21] - 2026-10-24

### Changed
- Read live Cook supervisors once per liveness pass

## [0.433.20] - 2026-10-24

### Changed
- Name the PR a diverged Cook destination does not head
- Upgrades release their remote runner drains on every terminal path and take over drains from terminal owners
- Isolate lab-runner tests that mutate process-global state; fix the workspace update lock race

## [0.433.19] - 2026-10-24

### Changed
- Keep the first cancellation cause when a second writer commits the same cancellation

## [0.433.18] - 2026-10-24

### Changed
- Bind the run timing context in the Lab staging state machine so source materialization sub-phases reach the run

## [0.433.17] - 2026-10-24

### Changed
- Derive an agent-task's state from its outcome with one mapping (#15718 step 5)

## [0.433.16] - 2026-10-24

### Changed
- Replace macOS process snapshots with in-process libproc enumeration
- Cook preview no longer inventories worktree cleanup to word a capacity hint

## [0.433.15] - 2026-10-24

### Changed
- Derive agent-task aggregate status and totals from outcomes with one definition (#15718 step 5)

## [0.433.14] - 2026-10-24

### Changed
- Time Lab source materialization sub-phases and drop the redundant sizing traversal

## [0.433.13] - 2026-10-24

### Changed
- Delete retired EntityRows legacy-key mirrors and no_op_gate_failed spellings
- Retire the pre-generation agent-runtimes migration
- Phase spans cover the whole Cook: absolute starts, wait/harvest/finalization spans, runs hotspots --coverage

## [0.433.12] - 2026-10-24

### Changed
- Cook reworks open PR destinations instead of routing them to themselves
- Finish Cook candidate commits on main: fix the tests #16374 left failing, keep the reaped-root harvest, test resume tree refusal (#16303 S2d)
- Pass the resolved Cook component into provider route resolution
- Move remaining self-timing onto phase spans; one run timing context in core (#16371 slice 2)
- move Cook self-timing from ad hoc duration fields onto phase spans

## [0.433.11] - 2026-10-24

### Changed
- Snapshot Cook file gates before adding component gates
- Skip live Lab readiness probes for read-polling and local commands

## [0.433.10] - 2026-10-24

### Changed
- Cook candidates are one immutable commit: stop producing and reading patch artifacts (#16303 S2d)

### Fixed
- validate trace assertions with the one contract type
- advance derived Cook destinations past finished PRs and live foreign owners

## [0.433.9] - 2026-10-24

### Changed
- own the setgid fixture with the caller's group so it holds on macOS
- Resolve the cook repository identity once during admission
- Lab returns the Cook candidate as a git bundle; controller fetches and verifies it (#16303 S2a)

## [0.433.8] - 2026-10-23

### Changed
- Read .source-revision before probing git for runtime revisions
- Resume, recover and adopt Cooks from the candidate commit (#16303 S2c)

## [0.433.7] - 2026-10-23

### Changed
- make mirrored-run polling incremental and reuse the caller's store
- Retire LabOffloadOverhead, deploy phase_history timing and StatusTiming onto phase spans
- Make run.phase_spans authoritative for Lab and release timings

## [0.433.6] - 2026-10-23

### Changed
- drop stale subtree/gate tests and serialize git-spawning subtree tests
- lab-runner: delete unreachable predecessor source-package scanner
- Promote fresh Cook candidates from immutable commits (#16303 S2b)

### Fixed
- Fix retry event identities for operation claims and replacement gates

## [0.433.5] - 2026-10-23

### Changed
- Recover agrees with status on a Cook's recoverable candidate

### Fixed
- surface failed step job causes in status

## [0.433.4] - 2026-10-23

### Changed
- Retire drained runner generations automatically after refresh
- Upgrade owns a drain window across controller and runners

### Fixed
- Fix executable fixture publication races across workspace tests

## [0.433.3] - 2026-10-23

### Changed
- Cook PR disclosure names the served model, not the routing tier
- Report recorded Cook failures and honor publication verdicts

## [0.433.2] - 2026-10-23

### Changed
- Converge Cook destinations before provider execution

## [0.433.1] - 2026-10-23

### Fixed
- thread committed_candidate through the phase-span gate wrapper

## [0.433.0] - 2026-10-23

### Added
- record phase spans on the run ledger and aggregate them in runs hotspots

### Changed
- Let focused cargo gates pass on substring selections; keep NoTests failing closed
- Run replacement gates at the Cook’s resolved placement
- Cook PR body: one Verification list and Gate N labels in the Cook run block

## [0.432.5] - 2026-10-23

### Changed
- Harvest records one immutable candidate commit; promotion gates on it (#16303 S1)

## [0.432.4] - 2026-10-23

### Fixed
- bound runner job messages in control-plane progress events

## [0.432.3] - 2026-10-22

### Changed
- Publish concise Cook reviewer dossiers

## [0.432.2] - 2026-10-22

### Changed
- bump homeboy-action to d6998a6 for the source-cache lock fallback

### Fixed
- Fix macOS system aliases for provider evidence
- Fix Cook PR URL resolution and remote-only branch adoption

## [0.432.1] - 2026-10-22

### Changed
- clear explicit root overrides when isolating HOME

### Fixed
- make repo-artifact continuation passes converge past an oversized artifact subtree

## [0.432.0] - 2026-10-22

### Added
- top-level runtime requirements in homeboy.json

## [0.431.21] - 2026-10-21

### Changed
- Read the inner gate config root explicitly in the extension-isolation test

## [0.431.20] - 2026-10-21

### Changed
- Cook PR bodies: one Verification line per gate, markdown prose, single AI disclosure
- Hydrate Lab gate dependencies on the runner, in the workspace the gate runs in

## [0.431.19] - 2026-10-21

### Fixed
- observe step jobs compacted before the driver polls

## [0.431.18] - 2026-10-21

### Changed
- Keep the failed-result cause test independent of the release clock
- Admit owner/repo in batch-prepare and name a failed step child's cause

## [0.431.17] - 2026-10-21

### Fixed
- probe nested review test gates with the gate's component inputs

## [0.431.16] - 2026-10-21

### Fixed
- render the no-change retry from the operator's template

## [0.431.15] - 2026-10-21

### Changed
- Run a script-only component's lint and test scripts on review shapes

## [0.431.14] - 2026-10-21

### Changed
- Accept cache-served hydration in durable Lab receipts

## [0.431.13] - 2026-10-21

### Changed
- Keep the rotation model when a Cook names only its backend
- Leave working-tree deletions out of changed-since selection
- bump homeboy-action to 33c4e93 so the baseline replays only candidate failures

### Fixed
- scrub inherited changed-scope env from widened and full runs

## [0.431.12] - 2026-10-21

### Changed
- Report a Cook verifying while a live driver runs its gates

## [0.431.11] - 2026-10-21

### Changed
- Mirror a redirected Cook's row onto its latest attempt

## [0.431.10] - 2026-10-21

### Changed
- bump homeboy-action to 4bb926f for the scoped differential baseline
- Leave a follow-up Cook's PR branch to finalization on a moved base

## [0.431.9] - 2026-10-20

### Changed
- Carry a Cook's notification route onto every attempt it registers

## [0.431.8] - 2026-10-20

### Changed
- Keep Homeboy root overrides inside isolated gate and test homes
- Refuse an issue-derived Cook destination that holds foreign history

## [0.431.7] - 2026-10-20

### Changed
- Close the Cook task issue from the PR body

## [0.431.6] - 2026-10-20

### Changed
- Show failed gate output in gate-fix prompt, status and diagnose
- Map the runner's installed browser cache into isolated Lab gates
- Stage only runner-portable content from provider agent dirs on Lab runners
- Widen a zero-selection changed-scope test run to the full suite when a test-harness config changed
- fix the missing-backend test, isolate the runner-temp flake, and repair the fake-Pi fixture

## [0.431.5] - 2026-10-20

### Changed
- Fingerprint gate failures by their identifying records, not volatile output
- verify-replacement: name the gate that kept the replacement proof from being green

## [0.431.4] - 2026-10-20

### Changed
- Promote a sole recoverable patch larger than 1 MiB; compare over-budget candidates by stored SHA-256
- agent-task recover with no step declares its cause
- run Lint in the reusable workflow so it shares the candidate binary
- Reconcile cancels a runner-backed run only when its exact job is gone

### Fixed
- scope nested integration tests and inline support modules to their owning target

## [0.431.3] - 2026-10-20

### Changed
- one shared Cook options group for cook and cook-batch
- Name daemon recover for queued work behind a dead daemon, and adopt for no_changes Cooks ahead of base
- Serialize Lab staging controller tests behind the isolated home lock

## [0.431.2] - 2026-10-20

### Changed
- Delete OpenCode from Homeboy core

### Fixed
- test refreshed dependency pins before tagging

## [0.431.1] - 2026-10-20

### Fixed
- Fix main: prune inventory and evidence-path tests follow the -homeboy-state sibling layout

## [0.431.0] - 2026-10-20

### Added
- version-file locks, GitHub-release and npm sources, and a same-major policy for stack edges
- refresh declared dependencies inside release commits
- add deps stack refresh with a breaking verdict per updated edge

### Changed
- Classify missing gate executables as invalid gate declarations
- agent-task recover: add replace-gates and publish steps; retire verify-replacement, record-replacement-gate-proof and finalize-pr --recover
- Type the last direct agent-task state writes through the transition module (#15718 step 4b)
- Explain substring cargo gate filters as gate declarations
- Re-run Lab workspace staging when its receipt was never written
- add end-to-end repository-cleanliness gate

### Fixed
- record Lab snapshot entries under their Git-tracked spelling
- size and reclaim bytes inside explicit Cargo target registrations
- reject unrunnable nested homeboy review test gates at admission
- move remaining in-tree .homeboy/ writers to Homeboy-owned state outside the workspace

## [0.430.1] - 2026-10-20

### Changed
- pass the merged-worktree probe in checkout-sizing tests

### Fixed
- cleanup nominates merged clean worktrees that plain remove accepts
- stop advertising recover for an agent-declared incomplete candidate

## [0.430.0] - 2026-10-19

### Added
- declared release gates run against the published artifact before tagging

### Fixed
- size Lab-placed Cook admission to the controller checkout
- bind a relative --path to the caller's cwd before durable staging, and report the checked directory
- promote a Cook whose provider resolved its own model
- size the attached Cook wait from the dispatched command when no plan was materialized
- keep runner workspace metadata and @file scratch outside the workspace tree

## [0.429.8] - 2026-10-19

### Changed
- Skip continuation alerts once the cook's terminal outcome is announced

### Fixed
- classify nested Homeboy gates with an unresolved target as gate declaration

## [0.429.7] - 2026-10-19

### Fixed
- read the dependency manifest from homeboy.json instead of homeboy-deps.json
- let review hand liveness back to output after setup

## [0.429.6] - 2026-10-19

### Changed
- Stop instead of re-running the provider when a succeeded runner result has no aggregate

## [0.429.5] - 2026-10-19

### Changed
- Keep redacted structured text parseable

### Fixed
- keep a status wait open while the Cook driver still owns the attempt
- judge provider liveness at observation time, snapshot inherited env, bound read-only busy waits by wall clock

## [0.429.4] - 2026-10-19

### Fixed
- refuse a Cook destination another Cook is still driving

## [0.429.3] - 2026-10-18

### Changed
- resume and retry hand Cook IDs to agent-task recover instead of re-deciding

### Fixed
- isolate load-sensitive agent-task tests and fix two underlying contention bugs

## [0.429.2] - 2026-10-18

### Changed
- the cook_delivery record is the only stored form of Cook delivery facts; delete legacy per-stage writes and derivation (#16049 slice 6b)

### Fixed
- treat a zombie-only process group as gone on Darwin
- fresh Lab cooks gate on their runner like continuations

## [0.429.1] - 2026-10-18

### Changed
- delete agent-task cook-continue; agent-task recover is the Cook recovery verb
- read Cook delivery facts through the typed read model; name the remaining raw artifact readers (#16049 slice 6a)

## [0.429.0] - 2026-10-18

### Added
- one agent-task recover entry point over a typed Cook recovery step (#16049 slice 4, #15925)

### Changed
- catch Cook-owned candidates up to a moved base inline and delete the moving-base recovery saga (#16049 slice 5)

## [0.428.34] - 2026-10-18

### Changed
- extract Cook delivery steps from run_cook_spine (#16049 slice 3)

### Fixed
- deliver work intents past a failing head; honest admission state for ready Lab runners
- declare component test secret_env names on Lab test offloads

## [0.428.33] - 2026-10-18

### Fixed
- treat Lab gate pre-handoff configuration errors as terminal and surface their cause

## [0.428.32] - 2026-10-17

### Changed
- one CAS writer for the persisted cook_delivery record (#16049 slice 2)

## [0.428.31] - 2026-10-17

### Changed
- isolate provider evidence, probe gate and probe timing per test (#14832, part 1)

### Fixed
- derive agent-task handoff wait from the workload's own budget
- treat an already released lease as a completed stop
- reap orphans and keep fixture git maintenance in the foreground

## [0.428.30] - 2026-10-17

### Fixed
- release declared gate workspaces and resolve their run authority for prune

## [0.428.29] - 2026-10-17

### Fixed
- workspace prune inventories every Lab workspace
- enforce the agent-task state transition graph at the write choke point

## [0.428.28] - 2026-10-17

### Fixed
- scope daemon job ownership projections to the daemon's own lease

## [0.428.27] - 2026-10-17

### Changed
- published candidates ignore a stale moving-base recovery

## [0.428.26] - 2026-10-17

### Fixed
- drop the unreachable moving-base finalization blocker superseded by the typed delivery read model
- derive recipe-store lifecycle stores from full roots
- stand down when an earlier run already tagged HEAD

## [0.428.25] - 2026-10-17

### Changed
- acquire release binaries through the canonical installer

### Fixed
- sweep runtime tmp and controller scratch so bounded passes reach reclaimable entries
- rotate automatic retention so an early phase cannot starve the rest
- keep polling through a reattach that waits out a contended generation lock

## [0.428.24] - 2026-10-17

### Changed
- one typed Cook delivery read model for status, verdict and summaries (#16049 slice 1)

### Fixed
- prune content-addressed Homeboy slots and protect every live link target
- runner-owned process guard scaled to cores, violation breakdown, actionable remedy

## [0.428.23] - 2026-10-16

### Fixed
- fetch a missing base ref in full clones before failing --changed-since
- Fix Playwright cache mapping for Lab gates
- keep the poll grace window when a job-owner reattach cannot reach the daemon yet

## [0.428.22] - 2026-10-16

### Fixed
- wait out a short runtime owner when an executed attempt cannot be requeued
- commit gate-green candidates on their verified parent when the base moves
- cook homeboy

## [0.428.21] - 2026-10-16

### Fixed
- leave a later attempt's terminal result to the running continuation
- count output as liveness until a gate emits its first HOMEBOY_PROGRESS marker

## [0.428.20] - 2026-10-16

### Fixed
- let children take title and commit subject from the agent form

## [0.428.19] - 2026-10-16

### Fixed
- commit the candidate under its PR title, not "fix: cook <repo>"
- do not publish a candidate the agent reports as incomplete

## [0.428.18] - 2026-10-16

### Fixed
- install release upgrades into the stage through the canonical installer

## [0.428.17] - 2026-10-16

### Changed
- fold single-owner contract crates into their owners

### Fixed
- cook homeboy
- enforce cancellation as a write invariant and drop the read projection

## [0.428.16] - 2026-10-16

### Changed
- remove timing races from three load-sensitive core tests
- keep workspace claim authority and composite claims in the coordination store

## [0.428.15] - 2026-10-16

### Changed
- keep deploy recovery checkpoints and admission in the coordination store

## [0.428.14] - 2026-10-16

### Fixed
- cook homeboy

## [0.428.13] - 2026-10-16

### Changed
- keep deploy lifecycle checkpoints on the runs row

## [0.428.12] - 2026-10-16

### Changed
- admit automatic retention through coordination leases

## [0.428.11] - 2026-10-16

### Changed
- keep terminal workspace authority in the coordination store
- replace PID-only dispatch and snapshot leases with coordination leases

## [0.428.10] - 2026-10-16

### Changed
- delete the Cook index.json compatibility file
- keep controller fallback receipts in the coordination store
- move package ownership and operation records into the coordination store

## [0.428.9] - 2026-10-16

### Changed
- Run Cook gate dependency setup under the gate environment
- delete reverse runner broker claim routes
- move the reaping audit into the coordination store

## [0.428.8] - 2026-10-16

### Changed
- delete reverse-connected runner mode
- delete the reverse pull worker

## [0.428.7] - 2026-10-16

### Fixed
- read changed files from diff --git headers

## [0.428.6] - 2026-10-15

### Fixed
- admit Lab prompts without the prose redaction heuristic
- materialize a no-change retry baseline from the empty promoted patch
- treat a no-edit attempt missing only review_form as verified no-change

## [0.428.5] - 2026-10-15

### Changed
- read orphaned zombie daemons as exited in chaos tests
- trim execution-step cutover

## [0.428.4] - 2026-10-15

### Fixed
- refuse controller version changes that would strand live runner jobs
- carry declared gate budgets to Lab runners
- never interrupt a remotely owned Cook attempt on observer exit

## [0.428.3] - 2026-10-15

### Changed
- prove execution-step crash recovery with real processes

### Fixed
- let a live typed owner supersede a foreign terminal stamp; refuse silent drops
- cook homeboy

## [0.428.2] - 2026-10-15

### Fixed
- withhold Cook failure alerts for already-resolved trackers
- make homeboy-core green on macOS controllers

## [0.428.1] - 2026-10-15

### Changed
- follow JobStore list order for same-millisecond jobs
- run Cook admission and retries through outbox steps

## [0.428.0] - 2026-10-15

### Added
- add v30 coordination primitive and migrate extension execute idempotency

### Changed
- collapse local controller generations into one state dir and job store

### Fixed
- harvest committed candidates regardless of outcome status

## [0.427.5] - 2026-10-15

### Fixed
- leave typed agent-task rows to their lifecycle reconciler
- treat a committed candidate on the destination as already applied

## [0.427.4] - 2026-10-15

### Fixed
- cut gate output excerpts on a character boundary

## [0.427.3] - 2026-10-15

### Fixed
- record a clean no-edit succeeded attempt as verified no-change

## [0.427.2] - 2026-10-15

### Fixed
- cook homeboy

## [0.427.1] - 2026-10-15

### Changed
- realign two cli_binary tests with the collapsed daemon and SQLite Cook index

### Fixed
- drop the early follow-up fence check that blocked Cook startup
- cancel fences the owning Cook mission

## [0.427.0] - 2026-10-14

### Added
- read rig workload files and let a workload file escalate safety

### Changed
- collapse daemon generations into one in-place daemon per state dir

### Fixed
- admit every descendant of the authorized step child at the start gate
- scope the store file to its schema version

## [0.426.2] - 2026-10-14

### Changed
- stop scanning Cook index files on every lifecycle store open
- serve run list rows without action eligibility

### Fixed
- pass the contribution chain through verified no-change attempts
- stop interrupts in-flight work and restarts in place to resume it
- never let a review-form no-change verdict decide the gated candidate
- admit a Cook step's pinned-runtime re-exec and fail Cook steps that never record a run
- one Cook verdict across runs show/dossier and agent-task status/diagnose
- recover terminal custody for direct runner dispatch attempts

## [0.426.1] - 2026-10-14

### Fixed
- run terminal Cook continuations in a supervised worker process

## [0.426.0] - 2026-10-14

### Added
- kind-agnostic workload engine and `homeboy workload` command

## [0.425.2] - 2026-10-14

### Fixed
- preserve prior failed attempt's candidate before re-cook dispatch

## [0.425.1] - 2026-10-14

### Fixed
- answer controller-local status from local state only

## [0.425.0] - 2026-10-14

### Added
- persist step terminal delivery and gate child starts

### Fixed
- reuse component gate workspace during promotion

## [0.424.1] - 2026-10-14

### Changed
- strip the scheduler's in-plan output dependency graph

### Fixed
- continue failed terminal continuations instead of stopping silently
- bound runner transport in control-plane progress events

## [0.424.0] - 2026-10-14

### Added
- defer homeboy release to components whose CI owns releases

## [0.423.1] - 2026-10-14

### Fixed
- require component lint gate before cook promotion
- preview and status report the readiness-bound model
- fold a pass's stale-run sweep into one summary notification
- carry session runtime env into runner jobs and document foreground-only exec

## [0.423.0] - 2026-10-14

### Added
- read runner artifacts from controller

### Fixed
- classify a verified unchanged no_op without a patch artifact as no-change
- open the observation store only for run readers

## [0.422.7] - 2026-10-14

### Changed
- schema v29 drops derivable mission tables and the triage table, compacts the store

### Fixed
- classify failed executor results in Cook

## [0.422.6] - 2026-10-14

### Fixed
- give the review-form nudge its own budget so green final attempts still request the form
- refuse review-form deferral for an empty change set
- rotate providers after a verified no-change attempt and surface skipped primary routes

## [0.422.5] - 2026-10-14

### Fixed
- route provider readiness checks to runner

## [0.422.4] - 2026-10-14

### Fixed
- release inventory apply claims with their own budget

## [0.422.3] - 2026-10-14

### Fixed
- add component default cook gates
- let inventory apply reconcile under its own claim and past expired intents

## [0.422.2] - 2026-10-14

### Changed
- one baseline/compare/gate engine for every kind

## [0.422.1] - 2026-10-14

### Changed
- Read workflow instances from retained daemon generations

### Fixed
- cook homeboy
- size the sealed staging request deadline to its payload

## [0.422.0] - 2026-10-13

### Added
- foreach fan-out; cook-batch compiles to a workflow; delete batch storage

### Changed
- size the oversize staging fixture from the source package bound
- delete the Linux-only fanout batch continuation test left behind by S6

### Fixed
- keep run records that own active worktrees; reconcile orphans from their terminal aggregate
- run replacement gates under declared supervision

## [0.421.0] - 2026-10-13

### Added
- every cadence and built-in homeboy.retention; delete schedule

## [0.420.1] - 2026-10-13

### Changed
- Validate reviewer-safe gates at Cook and cook-batch admission
- run and persist fuzz through the shared workload substrate
- delete the agent-task loop and controller

### Fixed
- classify a verified empty attempt as no-change, not a green candidate
- compile an acknowledged --model pin without a fallback rotation
- let create supersede a removed task-worktree record
- remap controller paths embedded in offloaded task instructions
- reconcile missing records per record instead of refusing the page under remote claim authorities
- bound controller scratch recovery to the attempt and reclaim aged recovery

## [0.420.0] - 2026-10-13

### Added
- link extension-declared HOME runtime dirs into isolated gates

## [0.419.2] - 2026-10-13

### Fixed
- restart dead generations in place so checkpointed driver work resumes

## [0.419.1] - 2026-10-13

### Changed
- queue deferred review tests as runner-wait steps and delete deferred-workload

### Fixed
- name the broken file when an entity config fails to parse

## [0.419.0] - 2026-10-13

### Added
- workflow driver, homeboy/workflow/v1, and the workflow verbs

### Changed
- run detached Cook as a daemon step with an admitted environment

### Fixed
- Homeboy authors no agent-facing prompt prose

## [0.418.16] - 2026-10-13

### Changed
- decouple Cook from the loop controller

### Fixed
- give Lab and local gates the admitted component's declared test secrets

## [0.418.15] - 2026-10-13

### Fixed
- expose admitted component's linked extensions in isolated gate HOME

## [0.418.14] - 2026-10-12

### Changed
- compare-and-swap non-terminal run transitions

### Fixed
- keep a first-attempt Cook baseline alive for detached Lab staging

## [0.418.13] - 2026-10-12

### Fixed
- size source artifacts for real plugins and skip gitignored trees

## [0.418.12] - 2026-10-12

### Fixed
- copy validation dependencies with their own gitignore excludes
- treat a daemon running a replaced executable as stale; retry stale-lease staging rejections

## [0.418.11] - 2026-10-12

### Fixed
- omit package-manager trees when copying a cached validation dependency out

## [0.418.10] - 2026-10-12

### Fixed
- report the tail of dependency command output, not its first line
- fail fast on unknown top-level commands

## [0.418.9] - 2026-10-12

### Changed
- delete triage, stack, fleet, db, logs, api and topology

### Fixed
- never ship package-manager trees with prepared validation dependencies

## [0.418.8] - 2026-10-12

### Changed
- delete the code audit, refactor, and issue reconciler stacks

## [0.418.7] - 2026-10-12

### Fixed
- repair the red full-suite Release run on main
- provision provider credential files on the staged cook path

## [0.418.6] - 2026-10-12

### Fixed
- cook homeboy
- serialize env-mutating tests on the shared env lock

## [0.418.5] - 2026-10-12

### Changed
- make agent-task status a pure projection
- delete legacy artifact provenance repair
- delete unused runs subcommands

### Fixed
- derive the controller identity from the machine id so read-only commands write nothing
- release job owners pinning a proven-stopped draining generation on attestation
- persist a stable controller identity instead of deriving it from the hostname

## [0.418.4] - 2026-10-12

### Fixed
- controller owns provider OAuth refresh; deliver declared credentials only

## [0.418.3] - 2026-10-11

### Changed
- delete legacy claim protocol and stored job compat

### Fixed
- launch direct daemon children from the daemon's own build

## [0.418.2] - 2026-10-11

### Changed
- Share Lab workspace bundles across concurrent children
- Report per-child phase in fanout progress
- Add agent-task fanout cancel

## [0.418.1] - 2026-10-11

### Changed
- delete legacy exec request decoding and unversioned admission
- delete broker legacy replay, untyped broker adapters and v1 handoff/staging schemas

### Fixed
- cook homeboy
- give Lab gates the runner's tool PATH
- carry the immutable execution bundle through durable Lab dispatch

## [0.418.0] - 2026-10-11

### Added
- move the durable job store from jobs.json to SQLite

### Changed
- expect blocked status for pre-child coordinator failure in CLI binary test
- delete legacy on-disk layout migrations
- delete deprecated aliases, flags and output mirrors
- delete legacy lease and child-identity recovery

### Fixed
- keep readiness verdict on unread request; deflake cleanup-grace and service-observation tests
- read stale_reason_code from compact daemon status so connect can replace a dead daemon
- render runner-owned guard policy into the service unit; name the ceiling in the remedy
- drop exited daemon candidates; pin load in Cook model-route test

## [0.417.20] - 2026-10-11

### Fixed
- let a daemon-local gate child wait for its recorded identity; surface the real gate setup cause

## [0.417.19] - 2026-10-10

### Changed
- publish the runtime-A pin into the managed store, as current controllers do
- delete legacy lifecycle record and loop migrations
- delete generation registry compatibility code
- squash schema migrations into a single baseline

## [0.417.18] - 2026-10-10

### Changed
- move remaining terminal writes onto compare-and-swap transitions

## [0.417.17] - 2026-10-10

### Fixed
- route candidate_recoverable recovery to cook-continue and stop pinning terminal resume

## [0.417.16] - 2026-10-10

### Fixed
- treat an already-active release as activated and converge runner-service binaries

## [0.417.15] - 2026-10-10

### Changed
- compare-and-swap terminal transitions for agent-task runs
- stop re-parsing the job store on every transaction; cap terminal history at 1 MiB
- transfer only commits missing from the runner's git object cache
- hash the daemon binary once per file identity
- stop re-running whole-checkout work for every dependency root

### Fixed
- plan size-independent runtime-tmp candidates before measuring
- pass the lifecycle store to records_with_health in read_active_records

## [0.417.14] - 2026-10-09

### Changed
- derive cancellation from the retained run.cancelled event

## [0.417.13] - 2026-10-09

### Fixed
- admit stale idle runner ownership

## [0.417.12] - 2026-10-09

### Changed
- drop the removed truncated-rotation budget from the continuation assertion

### Fixed
- report blocked admission cause
- resolve terminal projection pairs to the declared controller record instead of refusing them as ambiguous
- validate cook-batch previews

## [0.417.11] - 2026-10-09

### Changed
- model the retained generation job as a job owner, not a stored counter

## [0.417.10] - 2026-10-09

### Changed
- drop the RollingGeneration job counter; keep active_jobs as write-only compat

### Fixed
- surface stale controller on failures
- preserve prepared environment in verification shells
- keep supervisor budgets out of candidate repair

## [0.417.9] - 2026-10-08

### Changed
- derive ledger active-job counts from job owners; settle on cancel

### Fixed
- retire proven-stopped drained generations without an observed zero
- unblock provider diagnostics and follow-up lint gates
- gates follow cook placement; recover verification_pending via cook-continue
- deliver canonical read-only provider evidence
- resolve status references before artifact byte retrieval
- reap macOS controller death watchers

## [0.417.8] - 2026-10-08

### Changed
- derive generation active-job counts from jobs.json
- make configured provider rotation unconditional

### Fixed
- anchor Git-discovered ignored paths to the source root

## [0.417.7] - 2026-10-08

### Changed
- reduce controller fallback ledger to a pending-receipt queue

### Fixed
- respect controller capacity for Lab worktree creation

## [0.417.6] - 2026-10-08

### Changed
- declare isolated preview fixture prerequisites

### Fixed
- never persist a controller-derived PATH into runner env

## [0.417.5] - 2026-10-08

### Changed
- derive lifecycle from the owning run instead of mirroring it

### Fixed
- recognize owned tool activity in provider liveness
- retain controller custody during promotion recovery

## [0.417.4] - 2026-10-08

### Changed
- quarantine the #15524 same-child gate recovery test

### Fixed
- preserve contained dependency symlinks and modes
- explicit release for idle generations with unverifiable evidence

## [0.417.3] - 2026-10-07

### Fixed
- scope terminal Cook continuation ownership
- report refresh phases with one elapsed clock
- preserve the native macOS browser cache

## [0.417.2] - 2026-10-07

### Fixed
- persist zero-execution failures after queue claims

## [0.417.1] - 2026-10-07

### Changed
- update tests outdated by #15613 and #15614 (unblocks releases)

### Fixed
- retain exact artifact reference selectors

## [0.417.0] - 2026-10-07

### Added
- runners plan themselves with the daemon lifecycle planner (#15557 C5)

### Changed
- retire test-only production fossils
- exercise service-managed lease publication
- cover lease publication retry race

### Fixed
- preserve controller ownership during remote import
- bound duplicate discovery to one checkout
- keep continuation coordination on the controller
- preserve detached Lab replay ownership
- surface canonical lease observation verdict
- fail admission closed without a daemon lease

## [0.416.0] - 2026-10-07

### Added
- every mutating daemon entry point shares the lifecycle gate (#15557 C4)

## [0.415.0] - 2026-10-06

### Added
- daemon recover routes through the lifecycle plan (#15557 C3)

### Fixed
- remove duplicate resume policy initializer

## [0.414.0] - 2026-10-06

### Changed
- remove unused lint emission shim

## [0.413.0] - 2026-10-06

### Added
- lifecycle plan() picks exactly one next action from DaemonView (#15557 C2)

### Changed
- consolidate default and inline label oracles
- batch prune obsolete absence and parity fixtures
- retire sourceUrl read from opaque manifest data
- exercise both historical Cook runtime retries

### Fixed
- bind hydration readiness to install roots
- preserve observed launcher custody during runtime sealing
- initialize policy override when resuming private plans
- preserve caller checkout ownership through admission and retries
- stop the release consumer check from filing findings issues
- preserve submitted provider policy across machines
- paginate scratch resource inspection
- recover zero-execution retries across runtime pins
- preflight Cook runtime before retry action admission
- validate Cook retry runtime before reservation

## [0.412.0] - 2026-10-06

### Added
- Retry action carries a timeout override; cook-continue --timeout-ms reserves through it

### Changed
- publish fixture identity atomically and bound capture
- retire unscoped baseline fallback and optional scope
- retire inferred Cargo lifecycle and migration
- prune retired lifecycle wire absence assertions

### Fixed
- launch rotation candidate generations resident
- reconcile cancelled queued generation handoffs
- publish existing checkout ownership before runtime sealing

## [0.411.0] - 2026-10-06

### Added
- operator-attested recovery for dead remote generations

### Changed
- prune retired status flag absence assertions
- prune retired composition key compatibility fixture
- replace gate parity with evaluated wire oracles
- synchronize foreground proof through lifecycle state
- retire staging retention adapter and store migration
- isolate runner-owned fixture identity
- use canonical CLI fixtures in cancellation gates
- bound native cancellation proof
- reflect deferred cancellation failure
- verify fanout readiness cache sharing

### Fixed
- keep the connected runner daemon resident
- serialize cancellation with pending admission
- share fanout readiness across processes
- fence pending runner cancellation
- root pending cancellation transport

## [0.410.0] - 2026-10-06

### Changed
- consolidate trace labels into literal wire oracles
- cook-continue reserves retry successors through the control-plane Retry action
- retire the actual owned generation in recovery fixture
- consolidate bench artifact optional field fixtures
- retire execution-budget migration and mutating plan reads
- retire legacy readiness probe command descriptors
- CLI actions dispatch through the same registry as the daemon
- recover persisted follow-up intent through canonical lineage

### Fixed
- supervisor exits when its state directory is deleted
- restore native destinations and retain replay diagnostics
- adopt compatible source build cache ownership
- keep recovery on registered generation
- fence recovery against stale authority

## [0.409.0] - 2026-10-06

### Added
- add indexed active caller ownership

### Changed
- one stale-run reconciler in core; HTTP reads no longer write, the daemon tick reconciles
- consolidate cleanup labels and verify manifest round trips
- prune lifecycle label pin covered by literal wire assertions

### Fixed
- bound pre-routing runtime seal admission
- document active scope caller reference

## [0.408.1] - 2026-10-06

### Changed
- one RunStatus→control-plane state mapping; handed-off and stale runs are terminal

## [0.408.0] - 2026-10-06

### Added
- observe() returns one total lifecycle view of every generation (#15557 C1)

### Changed
- agent-task status reads a run through the same resolver as the daemon
- consolidate artifact type parity into envelope wire checks

### Fixed
- the run list includes every agent-task run, not only mission-bound ones
- retain verification across PR metadata edits
- persist attempt lineage in the recipe, written with the attempt
- preserve the shared liveness deadline and observation
- adopt color-safe exact test retry classification

## [0.407.4] - 2026-10-06

### Changed
- advertise Reconcile by the fleet reconciler's liveness rule

### Fixed
- recover the selected admission generation

## [0.407.3] - 2026-10-06

### Fixed
- an exiting Cook observer no longer cancels a verifiably live provider

## [0.407.2] - 2026-10-06

### Fixed
- preserve evidence transport causes
- one controller drives a Cook at a time

## [0.407.1] - 2026-10-06

### Fixed
- read attempt lineage through one function
- restore a green main after contract retirements and the fallback reconciliation pass
- admit configured model choices
- reuse the bound gate-fix remediation instead of dispatching a twin

## [0.407.0] - 2026-10-06

### Added
- extend the provider timeout while the agent is still making progress

### Changed
- chaos suite replaying lifecycle incidents; fix in-place restart admission

### Fixed
- judge converging runners against the installed controller

## [0.406.4] - 2026-10-06

### Changed
- Allow operator-attested recovery of exact dead-lease jobs

## [0.406.3] - 2026-10-06

### Fixed
- reconcile previews, loop status, and source probes no longer write lifecycle state

## [0.406.2] - 2026-10-06

### Changed
- call the command-step PATH directly; delete the rig toolchain provider

### Fixed
- preserve configured runtime in bash shells
- authorize exact run-owned runtime evidence
- invoke scoped generation stop with valid CLI args
- render default runner job lists
- resume pre-admission batches through native cook
- make default status compact and actionable

## [0.406.1] - 2026-10-06

### Fixed
- recover terminal custody from durable runner run resources

## [0.406.0] - 2026-10-06

### Added
- reject component path/path_setting that restate the automatic override

### Changed
- delete rig spec features with zero consumers

### Fixed
- bound retry caller contention
- own control-plane transactions
- bound control-plane writer admission

## [0.405.0] - 2026-10-06

### Changed
- retire legacy no-change review verdict alias

### Fixed
- use one durable owner for reconciliation

## [0.404.1] - 2026-10-05

### Changed
- consolidate notification wire fixtures and assert exact metadata

## [0.404.0] - 2026-10-05

### Changed
- replace vacuous secret metadata checks with exact wire assertions
- consolidate cleanup fixtures and assert exact wire fields
- centralize component workspace binding
- require explicit component registration evidence
- retire historical execution record identity decoder

### Fixed
- scope snapshot seed lookup to the source and own its execution
- return list rows under data.entities, always present, with legacy keys mirrored
- install --replace installs an extension that is not installed
- adopt a PR a concurrent publication created instead of failing

## [0.403.0] - 2026-10-05

### Changed
- replace artifact constant parity with independent wire assertions
- pin 23 enum labels to their serde wire form
- retire legacy scalar cleanup configuration
- share POSIX quoting and prune copy parity tests
- retire delimited extra-workspace input
- route private git probe helpers through core output primitives
- require canonical runtime selection fields
- retire v1 workspace verification and legacy hash traversal
- one shell_arg allowlist quoter, quoting empty arguments
- retire legacy capture decoding and stale test signals
- retire mission-keyed handoff ledger migration
- require structured daemon transport evidence

### Fixed
- bound runner exec argument construction and unify dispatch
- supervise deferred source materialization and report controller ownership
- provision absent manifest destinations through the native lifecycle
- bind lease stops to the registered generation store
- classify canonical identity command results
- preserve candidate refusal cause in durable status
- recover a poisoned upload registry and isolate daemon tests from HOME races
- pin cgroup directory lifetime and restore SIGKILL coverage
- converge managed runners to the installed controller, not the pre-upgrade build
- rotate deferred Lab reconciliation batches fairly
- restore reverse staging coverage and preserve first failure

## [0.402.0] - 2026-10-05

### Changed
- make typed Lab handoff the acceptance authority
- retire legacy gate satisfaction aliases
- parse gh pr view once behind a shared record
- restore isolated warm Cargo target script coverage
- verify private SSH directories and capability refusal
- preserve compiled action execution input
- retire alternate spec field contracts
- prune duplicate preset and gate-conversion coverage

### Fixed
- finalize an uncommitted candidate on its promoted parent instead of merging the base beneath it
- treat a live owner's promotion claim as in-flight, not durable_failure
- evict stale shared Cargo targets and name them in capacity recovery
- bound helper drain at shutdown and stop the completion sweep per item
- create evidence directories with private permissions

## [0.401.0] - 2026-10-05

### Changed
- rustfmt
- retire legacy findings migration

### Fixed
- a restarted daemon takes admission from a dead generation

## [0.400.2] - 2026-10-05

### Fixed
- preserve refresh ownership across progress heartbeats
- keep production capture after test-only items visible

## [0.400.1] - 2026-10-05

### Changed
- consolidate default-branch checks behind one API

### Fixed
- put the toolchain bin on PATH during Rust gate cache hydration
- add changelog entries for commits auto-included from an advanced remote

## [0.400.0] - 2026-10-05

### Changed
- share output-capture lexical scanning
- retain authoritative isolated-test retry evidence
- retire legacy evidence reconstruction

## [0.399.45] - 2026-10-05

### Fixed
- keep only the most recent Rust gate cache identities

## [0.399.44] - 2026-10-05

### Changed
- retire parallel vacuity lexical helpers
- provision the private upload parent explicitly
- cover successful private evidence chunk uploads

### Fixed
- cap the filesystem-relative free-space reserve at 64 GiB
- remove verified staging payload after publication
- open private upload descriptors for verification

## [0.399.43] - 2026-10-05

### Changed
- share lexical masks for test structure detection

### Fixed
- sync a plan runtime with its extension's shared-asset closure

## [0.399.42] - 2026-10-05

### Fixed
- defer a missing review_form to the cook loop instead of failing the provider

## [0.399.41] - 2026-10-05

### Fixed
- stop the daemon sweep from retrying unrefreshable mirrored runs forever

## [0.399.40] - 2026-10-05

### Fixed
- stop a foreground daemon on SIGTERM and by its lease

## [0.399.39] - 2026-10-05

### Fixed
- a component's rebuildable output no longer pins finished cook workspaces
- a Cook that fails after its run settled corrects the observation and re-notifies

## [0.399.38] - 2026-10-04

### Fixed
- find rustup in CARGO_HOME or ~/.cargo/bin for Rust gate caches
- never fail an upgrade on an idle externally supervised daemon

## [0.399.37] - 2026-10-04

### Fixed
- let a daemon on a replaced binary stop itself

## [0.399.36] - 2026-10-04

### Fixed
- resume checkpointed in-daemon controller work after a dead lease

## [0.399.35] - 2026-10-04

### Fixed
- honor explicit retries while preserving failed patches

## [0.399.34] - 2026-10-04

### Changed
- assert the resulting prepared snapshot identity

### Fixed
- a terminal run's exit code follows its recorded state
- create the Rust gate cache private regardless of umask
- hydrate provenance from the exact workspace
- retain terminal custody and fence explicit resume rearm

## [0.399.33] - 2026-10-04

### Changed
- replace release deadline race with a blocked-read fixture

### Fixed
- unify canonical review reads across clients

## [0.399.32] - 2026-10-04

### Fixed
- recoverable promotion accepts a bound pre-existing Cook baseline

## [0.399.31] - 2026-10-04

### Changed
- package tests don't depend on host free disk space

### Fixed
- restore remote-less reverse Cook acceptance coverage
- advance a retired issue-derived cook destination to the next generation
- report a replaced running executable instead of an opaque IO error
- share canonical PR receipt interpretation

## [0.399.30] - 2026-10-04

### Fixed
- keep supervising a detached cook until its child exits
- flatten multi-line gate summaries in reviewer evidence

## [0.399.29] - 2026-10-04

### Fixed
- flatten multi-line review_form prose so promotion accepts it

## [0.399.28] - 2026-10-04

### Fixed
- apply the pre-1.0 bump rule to the semver recommendation
- resolve relative validation dependencies against the declaring checkout
- give the runner service the user's login-shell PATH so per-user toolchains resolve
- never move a promoted candidate's destination to a newer pinned base on continuation

## [0.399.27] - 2026-10-03

### Fixed
- let an upgrade replace a daemon left on a replaced binary or held by a never-started queued job

## [0.399.26] - 2026-10-03

### Fixed
- wait for the runner's acceptance receipt instead of failing every detached Lab retry

## [0.399.25] - 2026-10-03

### Fixed
- continue a Cook from its candidate attempt when the latest retry failed before any provider ran
- reclaim interrupted scratch whose owner is dead and evidence is harvested

## [0.399.24] - 2026-10-03

### Changed
- install the published release binary instead of rebuilding Homeboy from source on runner refresh

### Fixed
- classify Homeboy capability-preflight gate failures as gate declaration
- admit a verified empty pathless patch at promotion
- keep a dispatched Cook retry baseline alive for detached Lab staging

## [0.399.23] - 2026-10-03

### Fixed
- keep the Cook recipe sensitive mapping projection derived from its attempt plans

## [0.399.22] - 2026-10-03

### Fixed
- retry promotion automatically after a gate setup failure
- adopt an existing unclaimed local branch instead of failing worktree creation
- merge paired broker credentials and report a missing submit credential as not ready

## [0.399.21] - 2026-10-03

### Fixed
- align release fixtures with their owning contracts
- verify fixture owners instead of aggregate cleanup
- execute isolated gates on admitted Lab runners

## [0.399.20] - 2026-10-03

### Fixed
- never hydrate dependencies inside nested repositories during gate setup

## [0.399.19] - 2026-10-02

### Fixed
- reject cooks whose gates need a missing dependency tool before any provider runs

## [0.399.18] - 2026-10-02

### Fixed
- retry cook attempts that produce no change instead of parking them

## [0.399.17] - 2026-10-02

### Fixed
- explain dependency gate setup failures

## [0.399.16] - 2026-10-02

### Fixed
- reject deferred acknowledgments for terminal wait callers
- initialize submodules and dependencies in cook checkouts before the provider starts

## [0.399.15] - 2026-10-02

### Fixed
- keep host Playwright browser cache visible to isolated gates
- apply controller transport to offline bundle hydration
- bind worker roots and retain bounded startup evidence

## [0.399.14] - 2026-10-02

### Fixed
- treat abbreviated SHA as same revision in extension parity

## [0.399.13] - 2026-10-02

### Fixed
- preserve terminal completion custody and stop stale retries

## [0.399.12] - 2026-10-02

### Changed
- prune duplicate rotation case and close silent-skip prerequisites

### Fixed
- ship tracked files that match secret-shaped default excludes
- cook homeboy
- resolve provider-declared secret sources in dispatch preflight
- bound and index workspace snapshot construction

## [0.399.11] - 2026-10-02

### Fixed
- cook homeboy
- preserve recovery evidence diagnostics and valid fixture drivers
- allow fresh loop starts before recovery ownership exists
- share supervised execution ownership across recovery boundaries

## [0.399.10] - 2026-10-02

### Changed
- prune discarded-result, duplicate, and retired provider tests

### Fixed
- anchor identity binding to retained workspace descriptor
- bind Cook identity to verified runner workspace

## [0.399.9] - 2026-10-02

### Changed
- match source error message by substring
- rustfmt regression test
- rustfmt

### Fixed
- restore Cook continuation from durable terminal receipts
- exclude runner-hydrated gitignored paths from snapshot content verification
- resolve linked extension source from git origin for runner parity

## [0.399.8] - 2026-10-01

### Fixed
- acquire refresh history selectively without controller admission
- separate Rust hydration budget from cache lock wait
- reactivate stopped workflows with fenced resume ownership

## [0.399.7] - 2026-10-01

### Fixed
- preserve secret plan through direct daemon submission
- bind deferred fallback receipts to exact runs

## [0.399.6] - 2026-10-01

### Changed
- rustfmt cook loop test assertion

### Fixed
- classify gates the shell rejects as invalid declarations, not baseline_red

## [0.399.5] - 2026-10-01

### Fixed
- separate candidate startup and service upgrade authority

## [0.399.4] - 2026-10-01

### Changed
- consolidate run-boundary error translation

## [0.399.3] - 2026-10-01

### Fixed
- bind transport retry claims to the replacement run

## [0.399.2] - 2026-10-01

### Fixed
- resume a promotion whose patch is already applied, and name failing IO ops
- retain daemon fixtures through cancellation completion

## [0.399.1] - 2026-10-01

### Fixed
- take a registered component's source checkout from its registration

## [0.399.0] - 2026-10-01

### Added
- add extension-owned independent AI review

### Changed
- share rooted run snapshots across discovery and detail
- share canonical subject and completion outcomes

### Fixed
- bind admission to a coherent service observation

## [0.398.11] - 2026-09-30

### Fixed
- bound detached lifetime and isolate background ownership

## [0.398.10] - 2026-09-30

### Fixed
- bind installer start gate to a POSIX shell descriptor

## [0.398.9] - 2026-09-30

### Changed
- rebind zero-execution runtime under the original task

### Fixed
- sync a run-plan's resolved runtime so its paths remap to the runner

## [0.398.8] - 2026-09-30

### Fixed
- hydrate partial-clone bundle objects in one batched fetch
- retire exact closed generations after absent lease stop

## [0.398.7] - 2026-09-30

### Changed
- retain immutable Cook binaries without draining execution
- pass admitted runtime manifest to execution pin

### Fixed
- replay canonical cancellation before upgrade admission
- contain command trees and reconcile orphaned execution

## [0.398.6] - 2026-09-30

### Fixed
- reuse corrected gate proof for candidate recovery

## [0.398.5] - 2026-09-30

### Changed
- move waiting reconciliation into WorkJob supervision

### Fixed
- don't require runner secret refs for controller-delivered provider secrets

## [0.398.4] - 2026-09-30

### Fixed
- release exact terminal attempt observers across retries

## [0.398.3] - 2026-09-30

### Changed
- consolidate project HTTP methods into one request

### Fixed
- quiesce cancelled commands and fence late completion

## [0.398.2] - 2026-09-29

### Changed
- delete retired detach-after-handoff shim

### Fixed
- treat an untracked primary manifest as machine-local config
- recover timed-out Cook candidates by ID

## [0.398.1] - 2026-09-29

### Fixed
- detach controller-only binary promotion from caller
- block skewed cook admission and report refresh progress
- simplify attempt status and terminal notify
- cache prepared validation dependencies by content

## [0.398.0] - 2026-09-29

### Added
- share cached provider capacity over HTTP

### Changed
- keep read resources runtime neutral

### Fixed
- consume resolver stdin before success fixture

## [0.397.12] - 2026-09-29

### Fixed
- trust completed retry receipt over stale plan copy

## [0.397.11] - 2026-09-29

### Changed
- synchronize active loop cancellation across daemon boundaries

### Fixed
- keep runner-exec terminal replays in observation store
- identify generic runner-exec observation ownership
- align post-sidecar tests and run deletion contract

## [0.397.10] - 2026-09-29

### Changed
- remove obsolete continuation sidecar importer
- recover terminal work from indexed intents

### Fixed
- surface runner resource-guard stops as typed blockers

## [0.397.9] - 2026-09-29

### Changed
- remove unused recovery wrappers

## [0.397.8] - 2026-09-29

### Changed
- isolate retry token fixture from host pressure

### Fixed
- preflight selected Lab provider secret refs

## [0.397.7] - 2026-09-29

### Fixed
- dispatch runner-local command in deferred staging; give silent git failures diagnostics

## [0.397.6] - 2026-09-29

### Fixed
- report worktree reserve shortfall in preview

## [0.397.5] - 2026-09-29

### Changed
- allow bounded CI startup for external check hydration

## [0.397.4] - 2026-09-29

### Fixed
- scope-independent lint baseline and gate-aware stall deadline

## [0.397.3] - 2026-09-29

### Fixed
- settle failed and idle loop work jobs
- hydrate empty prepared dependency directories

## [0.397.2] - 2026-09-29

### Fixed
- keep automatic Lab placement through resource admission
- retain unsafe assignment rejection in gate review
- use admitted component for PR publication
- publish reviewer-safe gate commands
- retain admitted component through finalization

## [0.397.1] - 2026-09-29

### Changed
- cargo fmt
- route terminal continuation through WorkJob

### Fixed
- wait for live terminal continuation claims
- include redacted stderr in failed provider readiness reasons
- keep a running provider's effect lease alive

## [0.397.0] - 2026-09-29

### Added
- prune exact terminal controller jobs

### Fixed
- surface daemon error details in failed exec requests
- give readiness its declared probe budget
- report lease recovery outcome accurately
- inherit existing pull request base before preview
- explain stale checkout in dry-run preview
- persist actual replacement plan in retry recipe
- retain live local retry owner during reconciliation
- notify only after terminal publication outcome
- surface bounded failed-gate evidence

## [0.396.8] - 2026-09-29

### Fixed
- dedupe Cook start notifications across continuations
- recover cancellation from durable event ledger

## [0.396.7] - 2026-09-28

### Fixed
- preserve first cancellation provenance
- admit Lab-placed cooks against runner, not controller, credentials

## [0.396.6] - 2026-09-28

### Fixed
- honor Cook progress while Lab binding is pending

## [0.396.5] - 2026-09-28

### Fixed
- cook homeboy
- allow durable gate environment corrections
- report manual finalization preflight progress

## [0.396.4] - 2026-09-28

### Fixed
- surface layered provider failure cause and record the deployed revision

## [0.396.3] - 2026-09-28

### Fixed
- recover exact rebased candidate
- preserve provider failure over harvest error
- retain cancellation response and explicit component
- reject staged runner provider query

## [0.396.2] - 2026-09-28

### Fixed
- schedule Lab terminal continuation as durable controller work
- prove merged PR ancestry before release convergence
- retain live capacity despite delayed job projection

## [0.396.1] - 2026-09-28

### Changed
- remove unused ambient-store wrappers

### Fixed
- disclose deferred Cargo gate selection in preview
- resume upgrade-blocked attempts from durable admission
- scope retry staging idempotency to request

## [0.396.0] - 2026-09-28

### Added
- author Cook PR titles in the review form
- add cook convenience aliases

### Fixed
- bound retained storage filesystem inventory
- bound duplicate artifacts in status
- route queued Lab retries through runner owner
- derive candidate-bound feedback defaults
- no-op subtree replay on later source tree

## [0.395.4] - 2026-09-28

### Fixed
- scope Lab systemd service and binary by controller

## [0.395.3] - 2026-09-28

### Fixed
- contain escaped installer descendants on timeout

## [0.395.2] - 2026-09-28

### Fixed
- surface durable Lab JSON staging cause

## [0.395.1] - 2026-09-27

### Fixed
- honor local placement on Cook retry
- reconcile interrupted owner in status
- reject unwritable binary targets before download
- admit green retried provider publication
- reproject sensitive mappings on Cook retry
- isolate shared Lab daemon by controller

## [0.395.0] - 2026-09-27

### Added
- disclose Cook preview budget

### Changed
- rustfmt

### Fixed
- resolve PR head repository from headRepositoryOwner so Cook stops closing its own PRs
- preflight Lab provider secrets before Cook admission
- include effective provider secrets in Lab staging preflight

## [0.394.1] - 2026-09-27

### Fixed
- converge refresh-homeboy --reconnect and name every failure cause

## [0.394.0] - 2026-09-27

### Added
- reconcile controller waits on orchestration ticks

## [0.393.0] - 2026-09-27

### Added
- share loop status and stop service across CLI and HTTP

### Changed
- assert watchdog cancellation without wall-clock race

## [0.392.0] - 2026-09-27

### Added
- project bounded directory evidence to Lab

### Fixed
- lease-fence stale controller daemon rotation

## [0.391.6] - 2026-09-27

### Fixed
- add scopes.package so completeness excludes don't hide releasable commits

## [0.391.5] - 2026-09-27

### Changed
- accept typed SSH transport rejection across hosts
- use unreachable TEST-NET runner fixture
- isolate audit provider startup from parallel registries

### Fixed
- use stage-aware inactivity deadlines

## [0.391.4] - 2026-09-27

### Fixed
- align Lab admission with ready runner evidence
- explain route-less notification handoff
- select compatible OAuth account defaults
- bound exact tracker activity lookups

## [0.391.3] - 2026-09-26

### Changed
- remove unused orphan adoption wrapper

### Fixed
- start installed daemon after binary swap
- bound default server list output
- classify unreachable SSH transport
- resolve runner patch artifacts by persisted id

## [0.391.2] - 2026-09-25

### Fixed
- fall back to the observation mirror for a missing aggregate and revert the CandidateRecoverable latch once resolved

## [0.391.1] - 2026-09-25

### Changed
- Diff open fuzz findings by fingerprint at every severity

## [0.391.0] - 2026-09-25

### Added
- run the Lab daemon as a runner-owned systemd service
- follow Lab jobs through the watch cursor only

### Fixed
- keep oversized materialized-env values off subprocess envp
- fail Cook admission fast on deterministic validation errors

## [0.390.1] - 2026-09-25

### Fixed
- report the latest attempt on the printed cook id
- reuse admitted component identity in lab staging

## [0.390.0] - 2026-09-25

### Added
- Runner API v1 watch operation with sequence resume

### Changed
- pin homeboy-action with full-suite escalation for harness changes

### Fixed
- make the homeboy-run artifact marker a generic default
- refresh auto-detected bump type after remote_sync fast-forward

## [0.389.0] - 2026-09-24

### Added
- add agent-task capacity for every rotation plan's capacity and reset

## [0.388.2] - 2026-09-24

### Changed
- pin homeboy-action with empty-inventory acceptance

### Fixed
- fix and verify the last 7 red tests on main

## [0.388.1] - 2026-09-24

### Changed
- pin homeboy-action with the retry-checkout subdirectory fix
- fix and quarantine core/agents red tests (homeboy#14984)

### Fixed
- a changed-scope run that selects zero tests is valid evidence

## [0.388.0] - 2026-09-24

### Added
- report per-account provider capacity in readiness

### Changed
- align aggregate dispatchability test with current readiness semantics

### Fixed
- fix and quarantine red homeboy-cli/homeboy-lab-runner tests

## [0.387.1] - 2026-09-24

### Fixed
- fail a declared registry publish that cannot authenticate

## [0.387.0] - 2026-09-24

### Added
- read locked versions from a dependency adapter's declared lockfile

## [0.386.0] - 2026-09-23

### Added
- report dependency stack edges behind their newest release

### Fixed
- keep the runner user's HOME for Lab jobs; report toolchain probe failures

## [0.385.4] - 2026-09-23

### Fixed
- let a component scripts.build artifact supersede a conflicting extension package

## [0.385.3] - 2026-09-23

### Fixed
- stop reporting an idle partial sweep as a retention failure
- keep --detach-after-handoff as a deprecated no-op
- let a stalled rotation carry its patch forward

## [0.385.2] - 2026-09-23

### Fixed
- take historical Cook index import off the submission hot path

## [0.385.1] - 2026-09-23

### Fixed
- install without running the readiness probe first

## [0.385.0] - 2026-09-23

### Added
- support project-level and project-scoped post:deploy hooks

## [0.384.1] - 2026-09-23

### Fixed
- admit local-runnable review gates instead of blanket-rejecting review test
- provision credential files for the plan-selected provider route
- accept suffixed issue URLs and unmaterialized worktree handles

## [0.384.0] - 2026-09-23

### Added
- surface unsatisfied provider native contracts

### Changed
- collapse duplicated action paths and fanout recovery ledger
- adopt loop control-plane actions
- wait for complete child PID publication

### Fixed
- pin test bare remotes to main instead of the host default branch
- stop lifecycle import re-entering itself through retry projection
- classify push transport and auth failures as retryable blocked actions
- persist detached Cook recovery linkage
- resolve created worktrees from the caller's source path
- cook homeboy
- expose refresh progress before build completes

## [0.383.15] - 2026-09-22

### Fixed
- preserve runner provider source delivery

## [0.383.14] - 2026-09-22

### Fixed
- stage monorepo components at their subdirectory

## [0.383.13] - 2026-09-22

### Fixed
- separate split timeout from git calls
- allow a transport-only route, consult its resolver
- harvest interrupted provider candidates
- do not claim artifact cleanup completion

## [0.383.12] - 2026-09-22

### Changed
- preserve gate events in cancel replay

### Fixed
- prefer typed provider timeout diagnostics
- reject incomplete connected runner status

## [0.383.11] - 2026-09-22

### Fixed
- return after durable handoff unless --wait
- accept a detached default tip in every default-branch check
- separate provider success from gate completion
- expose quarantine and cancellation provenance
- bind adoption merges to immutable remote base
- route explicit provider readiness to runner
- preserve typed daemon staging errors

## [0.383.10] - 2026-09-22

### Fixed
- keep Lab execution off hot controller
- migrate staging retention records
- accept detached default tip

## [0.383.9] - 2026-09-22

### Changed
- prove attachment remote_path precedence holds on checkout-less resolution

### Fixed
- classify storage failures for durable retry
- fail closed on wrong runner readiness scope

## [0.383.8] - 2026-09-22

### Fixed
- retain nested provider model provenance
- bound live repo artifact inventory
- reuse durably captured base during concurrent admission
- drain the child's stdout while it runs

## [0.383.7] - 2026-09-22

### Fixed
- classify gate remediation without provider identity
- align continuation recovery admission
- reclaim terminal controller scratch

## [0.383.6] - 2026-09-22

### Fixed
- allow bounded verification checks
- honor configured identity for Lab transport

## [0.383.5] - 2026-09-22

### Fixed
- bound aggregate repo artifact pages
- align dead-lease recovery planning
- a configured identity is the only identity offered

## [0.383.4] - 2026-09-22

### Changed
- stop hanging by not asking the cheap question through the expensive path

### Fixed
- stop a non-deterministic deadline test from gating releases
- select inline test modules beside their source
- serialize subtree output as a tagged object
- keep the real error in failure diagnostics
- stop gating deploy on undeclared-need extensions

## [0.383.3] - 2026-09-21

### Fixed
- carry extension-skipped components into real sweep results

## [0.383.2] - 2026-09-21

### Fixed
- route source changes to the tests that own them

## [0.383.1] - 2026-09-21

### Changed
- establish release gate fixtures instead of sampling host state

### Fixed
- harvest committed changes behind an empty provider patch
- reclaim squash and rebase merged task branches

## [0.383.0] - 2026-09-21

### Added
- expose provider capacity as typed readiness evidence
- publish configured git subtrees

### Fixed
- stop rsyncing directories into a live path in place
- require consent for model overrides
- pass action payloads through CLI
- preserve cancellation lifecycle classification

## [0.382.0] - 2026-09-21

### Added
- add remote release coordinate resolution
- durable Cook review feedback

### Changed
- centralize work supervision

### Fixed
- align auto preview with Lab admission
- report unavailable shared cargo reclaim
- preserve source build timeout state
- preserve detached child diagnostics
- project evidence for deferred workspaces
- converge doctor repairs safely
- share readiness cache across admission phases
- publish detached handoff before runtime admission
- stabilize authority locks and adoption replay fixtures
- preserve promotion failure causes
- bound Cook promotion admission waits

## [0.381.0] - 2026-09-21

### Added
- hand off authoritative GitHub checks

### Changed
- cover terminal owner pid projection

### Fixed
- reject invalid gates before provider remediation
- preserve daemon bootstrap diagnostics
- route configured transport during hydration
- add provider_ci to CookFinalization fixtures
- resolve first, then branch — checkout-less components work in every mode
- keep live promotion observable and refuse overlapping continuation

## [0.380.0] - 2026-09-20

### Added
- route component env through API v1

## [0.379.0] - 2026-09-20

### Added
- record provider usage accounting

### Fixed
- admit bounded module-scoped Cargo gates

## [0.378.0] - 2026-09-20

### Added
- resolve and deploy GitHub-Release-asset components without a source checkout
- honor HOMEBOY_CONFIG_ROOT and XDG_CONFIG_HOME in config root resolution

### Changed
- Migrate runner doctor tools to Extension API

### Fixed
- align Auto preview with detached admission
- pin release quality gate action
- stop consulting XDG_CONFIG_HOME; HOMEBOY_CONFIG_ROOT is the only explicit override
- --outdated / --all still hard-fail on missing local_path before checkout-less resolution runs
- ignore an inherited XDG_CONFIG_HOME that lives outside the resolved HOME

## [0.377.1] - 2026-09-19

### Fixed
- cook homeboy

## [0.377.0] - 2026-09-19

### Added
- retain cgroup memory evidence

### Fixed
- make archive-install target swap atomic via renameat2 exchange
- reject primary worktree dispatch
- thread the recorded component identity into Cook finalization

## [0.376.4] - 2026-09-19

### Changed
- give cook preview tests their own git fixture

## [0.376.3] - 2026-09-19

### Fixed
- let the detached launcher claim the handoff it owns
- verify the PATH-resolved controller after install
- reap unclaimed residue from durable registries

## [0.376.2] - 2026-09-18

### Fixed
- inspect config paths and schedule health without disk spelunking
- recover version-skewed lab daemons without interrupting proven work
- check resolved runner admission in cook preview

## [0.376.1] - 2026-09-18

### Fixed
- resolve unclaimed generation projections on reconcile
- fall back when auto's preferred runner is inadmissible
- reclaim stale markers on tick and surface consecutive failures

## [0.376.0] - 2026-09-18

### Added
- probe and bounded reconnect for auto placement; report dispatch readiness
- report resolved placement, and treat a deferred gate as deferred
- local dispatch admission ceiling; stop asking the agent to verify

### Changed
- stop using wp-codebox as the example agent backend

### Fixed
- report a failed cook accurately

## [0.375.0] - 2026-09-17

### Added
- add homeboy-edge-apply privileged config wrapper
- claim-aware workspace reclamation with reaping audit

### Fixed
- report one status for an unreachable edge-apply probe
- omit preview-generated run ids from Replay
- fingerprint timeout uncommitted worktree patches
- surface connect failure causes and stop Auto Cook parking on stale Lab
- admit preview replay for unmaterialized worktrees
- dispatch reliability — resolver surfacing, owned handoff claims, dispatch heartbeats
- make recover --yes self-sufficient for dead lease recovery
- report the real failure cause for daemon startup timeouts and pre-provider validation

## [0.374.6] - 2026-09-16

### Changed
- run CI for PRs with any base branch and on retarget

## [0.374.5] - 2026-09-16

### Changed
- Explain an SSH second factor instead of reporting a dead transport

### Fixed
- derive pre-provider phase and classification from outcome diagnostics
- surface runner id and remote workspace path per child
- tolerate not-yet-admitted children when reading status
- retain failed cook workspaces by default
- preserve run id lineage across transport retries
- key the prepared-source hydration cache on repository, not checkout path
- settle endpoint-proven terminal jobs during reconcile
- render cook-batch summary on successful outcomes
- name the root cause in diagnose instead of an empty summary
- branch task worktrees from the shared base

## [0.374.4] - 2026-09-15

### Changed
- replace synthetic reads with canonical ledger history

### Fixed
- scope generation retirement fencing to unsafe ownership
- survive startup when jobs outlive their generation
- keep changed-only review within the client window
- refresh automatic admission readiness
- bound repository-name and alias component selection

## [0.374.3] - 2026-09-15

### Changed
- materialize one declared snapshot selection

### Fixed
- propagate partial inventory continuation
- retire idle generations with preserved evidence

## [0.374.2] - 2026-09-15

### Changed
- bound session fixture socket reads

### Fixed
- make filtered discovery pages useful
- bound destination resolution
- retain nextest failure evidence

## [0.374.1] - 2026-09-15

### Changed
- use generation-owned controller job fixtures

### Fixed
- retire registered dead lease

## [0.374.0] - 2026-09-14

### Added
- publish immutable commit candidates

### Changed
- isolate release artifact lease directory

### Fixed
- bound candidate tag verification
- verify candidate asset identities
- verify immutable candidate publication
- bound recovery admission waits
- recover missing review forms
- bind candidate assets to authority manifest
- initialize repository integrity evidence at remaining call sites
- allow ignored repository portability policy
- scope paged discovery health

## [0.373.14] - 2026-09-14

### Fixed
- resume protected release PR creation
- recover zero-execution transport retries
- prevent lifecycle lock inheritance

## [0.373.13] - 2026-09-14

### Fixed
- support protected default branches

## [0.373.12] - 2026-09-13

### Fixed
- enforce root snapshot exclusions before tar

## [0.373.11] - 2026-09-13

### Changed
- align snapshot assertions with current contracts

### Fixed
- avoid Cook retry candidate projection recursion
- Fix retry action projection recursion
- bound control-plane action effect IDs
- preserve nested dependency vendors in snapshots

## [0.373.10] - 2026-09-13

### Changed
- single-source run reference metadata

### Fixed
- Fix canonical action admission and cancellation races

## [0.373.9] - 2026-09-13

### Changed
- isolate every swept runtime root

## [0.373.8] - 2026-09-13

### Changed
- await descendant readiness before root exit

## [0.373.7] - 2026-09-13

### Changed
- isolate descendant ownership per execution
- repair lifecycle gate regressions

### Fixed
- expand remote home paths in doctor probes
- reconcile admission job counts consistently
- bind shared runtime assets for extension execution
- fall back to SSH file transfer
- scope direct daemon lifecycle
- promote fresh refresh environments
- bypass bootstrap tool derivation
- bootstrap fresh SSH refreshes
- bootstrap disconnected refreshes
- retire proven stopped generations
- route dev sync through daemon
- accept dirty source snapshots
- report dev sync build failures
- retain runner package sources
- retain source build provenance
- retain installed package sources
- honor runner component paths

## [0.373.6] - 2026-09-12

### Changed
- replace racy scope census with owned discovery

## [0.373.5] - 2026-09-12

### Fixed
- restore controller-death watcher cleanup
- require explicit account credential selection

## [0.373.4] - 2026-09-12

### Fixed
- keep lifecycle routing read-only
- prevent daemon terminal-recovery recursion
- project verified pre-provider runner cancellations

## [0.373.3] - 2026-09-12

### Fixed
- Fix unscoped Cook component selection
- execute direct staged jobs through the daemon lifecycle
- ignore orphaned historical cook indexes

## [0.373.2] - 2026-09-12

### Changed
- Stop parallel verification serializing on Cargo locks

### Fixed
- align portable preflight gates
- honor dependency overrides and admit reusable task worktrees

## [0.373.1] - 2026-09-12

### Fixed
- report an incomplete release and undo its tag
- Fix staged dangling symlink identity

## [0.373.0] - 2026-09-12

### Added
- route provider effect reconciliation
- add idempotent provider effects
- route agent tasks through effect outbox
- persist action resource authority
- persist action effect identities
- add transactional action outbox

### Fixed
- validate attempts against the canonical index
- persist whole index and report retry outcomes
- resolve canonical and alias identities deterministically
- make action effects transactional
- reconcile ambiguous provider effects
- use canonical effect authority
- finalize control-plane recovery
- recover expired effect leases
- bind delegates to canonical runs
- make control actions durable
- replay durable queued retries
- canonicalize control-plane actions

## [0.372.3] - 2026-09-11

### Changed
- Name the blocker when a GitHub Release lookup cannot be answered
- Push the release branch and its tag atomically

## [0.372.2] - 2026-09-11

### Fixed
- make base preflight proxy-aware and diagnosable

## [0.372.1] - 2026-09-11

### Fixed
- let a terminal Cook release its stranded attempts

## [0.372.0] - 2026-09-11

### Added
- attribute the audit detectors phase with named spans and an unattributed-time self-check

### Fixed
- retain post-swap failure evidence
- settle terminal generation jobs
- probe lab artifact root
- defer unresolved preview base
- preserve terminal startup diagnosis
- surface silent provider startup diagnostics

## [0.371.9] - 2026-09-11

### Changed
- harden detached admission coverage
- cover interrupted detached admission

### Fixed
- retain explicit Cargo target lifecycle
- close detached admission races
- recover interrupted detached admission
- preserve rooted failure recovery
- root recovery command routing
- root finalization projections
- preserve rooted continuation semantics
- atomically publish detached supervision
- fence detached admission ownership
- bind reports to runtime stores
- persist detached handoff admission
- validate output before handoff
- admit before workspace bootstrap

## [0.371.8] - 2026-09-10

### Changed
- give each wire identifier one definition
- Accept review options after actions

### Fixed
- Fix lifecycle-owned snapshot recovery projection

## [0.371.7] - 2026-09-10

### Changed
- isolate execution provenance from the developer's installation

## [0.371.6] - 2026-09-10

### Changed
- Make agent-task inspection scoped and bounded

### Fixed
- preflight deferred worktrees

## [0.371.5] - 2026-09-10

### Changed
- reap fixture daemons during teardown

### Fixed
- report partial external storage inventory

## [0.371.4] - 2026-09-10

### Changed
- build the ssh fixtures once
- build the trace fixtures once per crate
- build the runs fixture once
- declare two copy-pasted helpers once

### Fixed
- fence retained count disagreement
- block-comment openers take precedence over doc line prefixes
- stop authoritative rebound through SSH

## [0.371.3] - 2026-09-09

### Changed
- share the conservative shell arg quoter
- one daemon response envelope
- one env guard instead of nine hand-rolled copies
- one promotion request type and one serialized shape
- Make artifact cleanup bounded and resumable without skipping candidates

### Fixed
- rename the promotion request in its integration test

## [0.371.2] - 2026-09-09

### Fixed
- overlay a registered component with its own checkout manifest
- restore the test build by dropping an unrunnable authority test
- expose pinned configured-daemon recovery
- preserve reconcile failure blockers

## [0.371.1] - 2026-09-09

### Changed
- one duration parser for every command surface
- declare the extension root manifest once

### Fixed
- initialize pre-execution blocker metadata
- bound fanout preview readiness admission
- resolve secret_env_projections from component settings in preflight.test_secret_env
- cover remaining fetch authority paths
- restore the workspace build for detached staging blockers
- stop reporting platform-split tests as shadowed coverage
- complete remote tracking fetch authority
- expose detached staging failures
- reuse authoritative rotation observation
- re-resolve binary after promotion
- persist lifecycle registry ownership
- keep preview provider readiness owned
- serialize remote tracking fetches
- canonicalize execution mirror run identity
- remove derived job authority

## [0.371.0] - 2026-09-09

### Added
- update queued Cook placement
- version heartbeat renewal API

### Fixed
- heartbeat runner-owned Cook startup
- report only enforced probe limits
- retain doctor failure causes
- expose Cook before local startup
- bound and diagnose full inventory probes
- classify admission reservations as sidecars
- discover unmaterialized Cook admissions
- preserve draining generation ownership
- preserve compact daemon lease identity

## [0.370.1] - 2026-09-09

### Changed
- stop paying production probe budgets and thousand-entry fixtures in tests
- Remove retired control-plane projections
- Extend the generic control plane
- root the refresh path so its tests leave the global home lock

### Fixed
- prioritize explicit lease adoption
- route selected credentials to Lab runners
- require targeted runner admission

## [0.370.0] - 2026-09-08

### Added
- inspect durable jobs

### Changed
- Rotate local daemon generations

### Fixed
- honor managed extension snapshots

## [0.369.10] - 2026-09-08

### Fixed
- refresh managed extension caches before admission
- retain explicit runner for provider readiness
- protect reachable stale owners
- stage the materialized Cook workspace
- compact default status output
- stop summarizing an unexecuted test gate as "Tests failed"

## [0.369.9] - 2026-09-08

### Fixed
- hydrate historical adoption base
- authenticate adoption reuse fingerprint
- reap detached descendants on runner cancellation
- bind adoption promotion reuse

## [0.369.8] - 2026-09-08

### Fixed
- skip empty package hydration
- surface apply-ready candidates

## [0.369.7] - 2026-09-08

### Changed
- Distinguish unverified provider authentication in runner doctor

### Fixed
- project admission retry status

## [0.369.6] - 2026-09-08

### Fixed
- render external storage provider commands
- retain snapshot staging ownership
- admit exhausted Cook retries
- carry provider credentials as SecretEnvPlan references in reverse-runner Cook handoff
- bound reconciliation passes
- resolve abbreviated refresh authorities
- protect temp Cargo targets
- Fix queued Cook readiness rearm dispatch
- compare full build identities

## [0.369.5] - 2026-09-07

### Fixed
- defer provider credentials to runner

## [0.369.4] - 2026-09-07

### Changed
- Make reserve-pressure Cook failures actionable

### Fixed
- recover merged finalizations
- retain manual retry scope
- recover interrupted replacement gates
- retain full source commit
- make the exported TMPDIR socket-safe after canonicalization

## [0.369.3] - 2026-09-07

### Fixed
- quote refresh authorities individually

## [0.369.2] - 2026-09-07

### Fixed
- preserve detached admission diagnostics
- resolve local tools without a login shell

## [0.369.1] - 2026-09-07

### Changed
- root workspace prune tests off the global home lock

### Fixed
- preserve retained artifact evidence
- resolve managed adoption source

## [0.369.0] - 2026-09-07

### Changed
- root snapshot sync tests off the global home lock

### Fixed
- recover pending verification

## [0.368.0] - 2026-09-07

### Added
- add typed execute API

### Changed
- satisfy rustfmt on the harness-only closure
- assert canonical review evidence
- share one git output helper across crates
- format review imports
- canonicalize durable review
- use the shared git fixture helper
- return canonical promotion acknowledgement
- normalize git fixture helpers onto the identity-neutral contract
- use a shared identity-neutral git helper
- centralize action result decoding
- own cancellation convergence

### Fixed
- recover mirrored evidence from the job owner
- treat test-harness config as source-relevant
- retain promotion setup evidence
- secure durable review handoffs
- preserve review handoff inputs
- preserve merged promotion projection

## [0.367.15] - 2026-09-07

### Changed
- return canonical resume acknowledgement
- use the shared git fixture helper
- return canonical retry acknowledgement

### Fixed
- recover finalized changelog history
- enforce changelog ownership in lint
- restore generated changelog history

## [0.367.14] - 2026-09-06

### Changed
- return canonical reconcile action
- cover explicit timeout cancellation
- remove controller artifact URL probes

### Fixed
- bound global snapshot
- discover extension JSON workloads
- default job list to live jobs
- keep fuzz detach policy controller-side
- reap process groups on cancellation
- include remote stdio in job logs
- report capability admission failures
- cancel unset agent-task waits
- honor cancelled terminal status
- block detached capability drift
- project terminal timeout cancellation
- fence detached staging readiness
- stabilize readiness provenance evidence
- preserve timeout detach default
- detach accepted jobs after wait expiry
- withhold unserved artifact URLs
- avoid stale current version claims

## [0.367.13] - 2026-09-06

### Changed
- use the shared git fixture helper
- narrow the agent-tasks facade to its consumers
- use canonical status resources
- remove the orphaned gate-feedback baseline seam
- delete unreferenced public functions

### Fixed
- cook homeboy
- retrieve persisted comparison artifacts
- preview directory comparison artifacts
- expose comparison result refs

## [0.367.12] - 2026-09-06

### Changed
- stop publishing internal-only modules

## [0.367.11] - 2026-09-05

### Changed
- share one work-job phase and liveness check

## [0.367.10] - 2026-09-05

### Changed
- assert continuation state through lifecycle records
- own Cook continuation state in lifecycle records

### Fixed
- admit fetched base when origin is unreachable

## [0.367.9] - 2026-09-03

### Changed
- simplify proof dependencies
- centralize aggregate transitions
- collapse control-plane dispatch
- Gate Lab provider readiness on extension parity

### Fixed
- embed owned remote payload once
- let scoped continuations finish
- admit local refresh on controller
- normalize readiness diagnostics
- fence cancelled Cook retries
- converge stale local daemon
- pin preview base for replay
- avoid unsafe ahead guidance
- bound cancel output
- return update help locally
- project refresh typed failures
- admit runner-skewed cooks to upgrade
- reconcile active job ownership
- disambiguate finalization components
- preserve Cook repository paths
- Fix readiness contract compile gates

## [0.367.8] - 2026-09-03

### Fixed
- signal output drain before decoding

## [0.367.7] - 2026-09-03

### Added
- add materialized rig contract
- version claim API
- bound the release artifact store per repository
- add resource topology contract
- allow Cook provider route override
- register agent-task executors through Extension API v1
- persist multi-repository cook waves

### Changed
- align fanout replay with admission blockers
- format release artifact cleanup
- own exec orchestration in runner API
- format controller runtime retention test
- remove inert side-effect seams
- derive command docs at runtime
- remove promotion provider abstraction
- remove configured providers
- type workspace authority sidecars
- derive actions from extension catalog
- resolve policy through extension catalog
- canonicalize stored execution records
- unify current submission input
- route actions through API v1
- format continuation exports
- align preflight fixture base
- make reverse claims envelope-only
- single-source capability script projection
- Complete the controller upgrade queue
- make lifecycle executor validation an explicit dependency
- Finalize provider worktrees explicitly
- share component registration fixture
- consolidate shared Git fixture execution
- Keep Cook retries on their controller
- collapse Lab refresh handoff
- unify direct daemon submission
- adopt merged PR lifecycle reconciliation
- Migrate deployment providers to Extension API v1
- Migrate external check resolvers to Extension API v1
- Finalize successful candidate adoption correctly
- Bind cleanup apply retries to active work
- Report incomplete synchronous cleanup honestly
- Scope artifact cleanup to the requested checkout
- Honor configured executable tool probes
- submit execution envelopes
- Migrate recipe providers to Extension API v1
- Unify review test execution plan ownership
- Unify candidate and baseline gate execution
- separate record decoding from schema acceptance
- Remove Runner contract Lab dependency
- Expose rig package root to bench extensions
- Execute declared test plans through typed gate lifecycle
- Migrate environment resolution to Extension API v1
- share duplication indexes
- build exact duplicate index once
- Migrate fingerprint scripts to Extension API v1
- declare bounded fanout test plans
- Migrate runner availability to API v1
- retire policy baseline ratchet
- Centralize extension manifest loading
- Add Runner API readiness operation
- Migrate refactor analysis to Extension API v1
- Preserve durable candidate presentation
- Migrate runner capability admission to API v1
- remove ambient component test wrapper
- Test runner reconciliation claim replay
- remove test-only production scaffolding
- Resolve formatting through Extension API v1
- Verify runner reconciliation projection
- Defer stale descendant releases
- Recover admitted runner jobs without a PID
- Diagnose queued runner ownership
- Queue concurrent controller upgrades
- Resolve file capabilities through Extension API v1
- Add Runner API v1 capabilities operation
- retire expired compatibility flags

### Fixed
- generate recovery changelog
- bind timeout candidate provenance
- preserve current retention categories
- preserve capability probe evidence
- bound workspace synchronization
- align retry projection with admission
- recover repeated push races
- gate reference against live Clap
- bind portable readiness to gate
- preserve native promotion scope
- project rig workload inventory
- retry unmaterialized Cook admissions
- use component version for containment
- preserve native Cook worktree ownership
- redact rotation diagnostics
- defer unconfirmed auto Cook placement
- fence stale startup cleanup
- reject malformed canonical claims
- version provider action contract
- surface provider rotation causes
- clarify provider readiness next action
- refresh stale auto Cook placement
- fence Cook generation admission
- derive controller runtime eligibility from retention decisions
- reclaim runtime-temp locks from exited owners
- reload materialized aggregate bytes
- reload selected cook candidate
- fund fanout child retry budgets
- project live provider progress
- validate live inference readiness
- preserve interrupted fanout child state
- distinguish retained candidates
- resolve ambient fanout notifications
- validate promotion base before mutation
- rotate quota-blocked providers
- admit controller-owned promotion
- cook homeboy
- deny retryable dispatch admission
- admit submitted plans before running
- preserve task deadlines and containment
- bind queued readiness admission
- trust the admission-derived plan post-admission
- persist admitted provider readiness route
- integrate readiness invocation deadlines
- close readiness routing blockers
- harden provider readiness remediation
- preserve provider readiness routing
- bind readiness probes to selected credentials
- route provider readiness across rotation
- validate queued finalization dispatchers and rearm identity
- close continuation landing gaps
- finalize continuation recovery
- harden continuation recovery invariants
- close continuation preflight gaps
- harden continuation preflight admission
- make continuation preflight read-only
- resolve equivalent controller artifact projections
- fault-isolate configured provider inventory
- carry Cook pinned base into snapshot
- bound changed-only audit
- preflight dirty checkout
- bind Cook harvest workspace
- infer repo from target worktree
- scope workspace recovery to explicit owner
- restrict extension command suggestions
- promote unresolved preview diagnostics
- keep metadata show local
- preserve durable runtime refresh context (#14111) [AI: OpenAI GPT-5.6 Terra via OpenCode]
- preserve retryable fanout admission
- validate fanout preview providers
- retain live admission claims
- update relink provenance atomically
- unify provider readiness verdict
- bound readiness invocations
- compact cook-batch help
- supervise explicit local submissions
- persist Cook before resource admission
- emit terminal Cook preview
- converge bounded doctor recovery
- resolve nested runtime package roots
- bind harvest to remapped workspace provenance
- converge cancelled provider ownership
- preserve timeout workspace candidates
- hydrate nested component dependencies
- retain clean dispatch snapshot for harvest
- project terminal notification state
- preserve partial upgrade diagnostics
- compare replacement candidate fingerprints
- retain list diagnostics
- persist refresh phase progress
- validate fanout provider admission
- retain gate-blocked candidates
- diagnose invalid provider contracts
- validate batch targets atomically
- preserve target version diagnostics
- skip mutable tagged recovery gates
- authenticate detached staging requests
- preserve subdirectory component identity
- retain partial component inventory

## [0.367.6] - 2026-08-31

### Fixed
- Fix portable release preflight output

## [0.367.5] - 2026-08-31

### Changed
- Migrate runner list to API v1
- Bound default operator payloads

## [0.367.4] - 2026-08-31

### Changed
- make self-audit advisory
- Route compiler warnings through Extension API v1
- Define Runner API v1 discovery operations
- Simplify Homeboy tests and CI policy
- Define Runner API v1 handshake
- Terminalize verified no-change before Cook-wide candidate selection

### Fixed
- keep reconciliation store-rooted
- require live credential verification

## [0.367.3] - 2026-08-31

### Changed
- Route capability resolution through Extension API v1
- Remove generic Runner exports from the Lab contract
- Migrate extension inventory to v1 API

### Fixed
- make setup timeout configurable
- Fix intentional no-change Cook outcomes
- accept repository path targets
- recover persisted manual intents
- finalize rotated provider candidates
- make dirty recovery adoption executable
- preserve Git extra workspaces
- terminalize runner pre-provider failures

## [0.367.2] - 2026-08-31

### Changed
- add native worktree handoff freshness proof
- Consolidate runner workspace transfer accounting

### Fixed
- finalize patches on merge baselines
- Fix Cook isolated snapshot promotion base

## [0.367.1] - 2026-08-31

### Changed
- Pin explicit Cook model routes
- Define Extension API v1 catalog resolution
- Preserve declared capability contract versions
- Define Extension API v1 descriptor handshake
- Consolidate runner execution context markers

### Fixed
- clarify cwd repository inference
- Fix concurrent release tag handoff

## [0.367.0] - 2026-08-30

### Added
- add canonical discovery service

### Changed
- Remove flat extension fingerprint export
- Treat capacity reserves as advisory
- Remove flat extension recipe-run exports
- Consolidate persisted runner session contracts
- Consolidate runner workspace state contracts
- Remove low-signal build smoke test
- Remove extension validation facade
- Consolidate runner resource telemetry contracts
- Consolidate runner artifact result contracts
- Consolidate extension catalog projections
- Consolidate runner capability contracts
- Complete extension invocation provider ownership

### Fixed
- Fix native Cook worktree convergence
- Fix portable rig Lab handoff

## [0.366.1] - 2026-08-30

### Changed
- Trust reconciled runner version
- Dissolve mixed extension maintenance ownership
- Remove stale runner recovery wrapper
- Consolidate runner lifecycle contracts
- remove duplicate legacy runtime accessor
- Complete extension invocation runner ownership
- Route controller retries through control plane actions
- Validate action payloads before admission
- Route durable promotions through control plane actions
- Route resume consumers through control plane actions
- Route retry consumers through control plane actions
- Route reconcile apply through control plane actions
- Add canonical idempotent cancel action
- Stop duplicate generated release runs
- Consolidate extension lifecycle source APIs

### Fixed
- Fix Cook continuation remediation
- Fix interrupted release asset recovery
- Fix source upgrade runner revision
- Fix native Cook workspace readmission

## [0.366.0] - 2026-08-30

### Added
- hand off synced workspace refs

### Changed
- Consolidate extension provider registry
- Consolidate extension readiness ownership
- Consolidate extension invocation ownership
- Correct runner contract lock ownership
- Narrow Runner API work to contracts
- Preserve runner request environment plans
- Establish core-owned Runner API
- Consolidate extension resolution ownership
- Consolidate extension catalog ownership
- remove child recovery migration alias

### Fixed
- Fix nested Lab command placement
- Fix prepared source cache publication race
- validate dependency hydration outputs
- promote provider failure diagnostics

## [0.365.2] - 2026-08-30

### Changed
- cover candidate-derived Cook title
- Consolidate extension lifecycle ownership
- return canonical status resource
- Apply prepared deploys with bounded concurrency
- Consolidate extension API ownership
- Regenerate CLI command contract
- Remove deprecated daemon recovery confirmations
- Reuse prepared deploy payloads across targets
- Remove extension discovery re-exports

### Fixed
- derive Cook pull request titles
- preserve upgrade failure streams
- recover detached Cook retries
- recover missing promotion aggregates
- preflight rig runner tools

## [0.365.1] - 2026-08-30

### Changed
- Remove daemon recovery help negotiation
- make status reads non-reconciling
- stop compiling unused fixtures
- reuse socket helper binary
- observe cancelled child exit
- remove real-time check waits
- Validate imported lifecycle provenance
- Test worktree import and finalization lifecycle

### Fixed
- admit unregistered cwd repositories

## [0.365.0] - 2026-08-30

### Added
- add plan-bound worktree retention

### Changed
- Add native worktree import and finalization commands
- Remove extension merge re-export
- Remove unused extension store re-exports
- Remove extension execution-context re-exports
- remove dead work error projections
- delete legacy cook work drivers
- Return canonical event pages from logs

## [0.364.21] - 2026-08-30

### Changed
- root artifact handlers at dispatch

### Fixed
- infer binary method for release pins

## [0.364.20] - 2026-08-30

### Changed
- Remove extension update-check re-exports
- Remove dead extension scope aliases
- Remove extension readiness re-exports
- Remove extension grammar re-exports
- Remove core extension glob re-export
- Unify control-plane event streams

### Fixed
- persist canonical child lineage
- preserve shared child root cause
- honor snapshot excludes during harvest
- persist inspectable operation progress
- report child execution placement
- persist interrupted local owner cause

## [0.364.19] - 2026-08-30

### Changed
- Move bridge status onto control-plane run
- Fold extension subsystem into core
- Unify canonical control-plane run detail

## [0.364.18] - 2026-08-30

### Changed
- remove dead retry handoff helper
- remove stale scheduler and retry fixtures
- drop fabricated dependency evidence paths
- remove stale promotion review fixtures

### Fixed
- preserve gitignore reinclusions
- keep job logs concise
- preserve observation creator version
- scope staging handles to owners
- reconcile idle queued runner residue
- Fix Lab linked worktree materialization

## [0.364.17] - 2026-08-30

### Changed
- Type lifecycle hook events
- group durable Cook request
- remove stale direct routing fixtures
- Delete control-plane compatibility scaffolding
- Simplify the control-plane read API

### Fixed
- bound compact provider dispatchability
- separate lifecycle and tracker identity
- reconcile terminal job observations
- preserve Lab proxy ownership through provider_start

## [0.364.16] - 2026-08-30

### Changed
- load leases from the config root
- remove stale lint integration fixtures
- decouple digest cache from pin setup reads
- prune stale policy and help assertions
- remove obsolete explicit run id rejections
- remove stale scope migration checklist

### Fixed
- keep cleanup noise out of command results
- honor injected readiness observation

## [0.364.15] - 2026-08-30

### Changed
- prune stale lifecycle assertions
- Preserve root release tag namespaces
- Recover fanout planning, placement, and convergence contracts
- Preserve detached Lab staging ownership
- read the blocker from normalized full status

### Fixed
- canonicalize staging worktree handles
- materialize executable Lab retries
- protect live managed worktrees from foreign writes

## [0.364.14] - 2026-08-29

### Changed
- Report review-form deadlines truthfully
- Stage provider evidence outside candidate worktrees
- Type recipe_run_providers and empty the extra buffer
- Add a typed orchestration service and Lab HTTP vertical
- Consolidate Cook service API
- Provision runtime settings for extension scripts
- Promote audit to a first-class extension capability

### Fixed
- preserve excluded snapshot directory roots
- preserve local Cook ownership
- resolve catalog secret_env per requiring provider

## [0.364.13] - 2026-08-29

### Changed
- Make status report canonical control-plane identities
- Report the commit a rolled-back release actually created

## [0.364.12] - 2026-08-29

### Changed
- Name the unmet Lab staging requirement
- Add the control-plane identity contract
- Root reverse Cook runtime fixture
- Root controller runtime pins in lifecycle stores

## [0.364.11] - 2026-08-29

### Changed
- Derive controller-runtime pin retention from lifecycle mutability
- Pin canonical enum wire labels
- Hydrate structured provider errors in diagnose
- Bound hermetic test execution
- Unify fanout preview help
- Rotate blocked provider accounts

### Fixed
- Fix worktree provider cleanup contract

## [0.364.10] - 2026-08-29

### Changed
- Report truthful fanout command outcomes
- Delete duplicate executor artifact roots

### Fixed
- key the provider catalog by the config root it came from

## [0.364.9] - 2026-08-29

### Changed
- Root promotion scratch in its observation store
- Honor configured worktree-provider cleanup timeouts

## [0.364.8] - 2026-08-29

### Changed
- Isolate lifecycle test fault providers
- Preserve repository identity during fanout provisioning

## [0.364.7] - 2026-08-29

### Changed
- Stabilize retryable Cook test isolation

## [0.364.6] - 2026-08-28

### Changed
- Converge a base that advanced during a Cook run
- Allow first-cook promote when destination dirt matches the candidate

## [0.364.5] - 2026-08-28

### Changed
- Treat a supervising local cook lease as ownership

## [0.364.4] - 2026-08-28

### Fixed
- follow the runner's admission rule in manifest preflight

## [0.364.3] - 2026-08-28

### Fixed
- install the executor providers the fixtures dispatch against

## [0.364.2] - 2026-08-28

### Fixed
- give repo-artifact scanning a wall-clock budget
- stop reporting a zero-exit partial result as a failure
- separate liveness from build freshness

## [0.364.1] - 2026-08-27

### Fixed
- suppress the staged convergence items, not their module
- keep the preview destination contract on both sides
- defer legacy manifest compatibility
- plan explicit missing destinations

## [0.364.0] - 2026-08-27

### Added
- separate executing work from open resources

### Fixed
- terminalize orphaned staging dispatch jobs

## [0.363.3] - 2026-08-27

### Fixed
- treat an exhausted category budget as continuation, not failure
- recover only an incomplete admission
- bound the compact activity projection
- render recovery attestation once
- bind admission recovery to recipe

## [0.363.2] - 2026-08-27

### Changed
- apply rustfmt
- give the pin check one construction site and one owner per concern

### Fixed
- dedupe package coverage on declared artifact path
- give registered primary fixtures a resolvable default branch
- bound observable config reads
- preserve continuation preflight identity

## [0.363.1] - 2026-08-27

### Fixed
- count one archive referenced twice once

## [0.363.0] - 2026-08-27

### Added
- decide repair convergence as a pure function
- bump stale workflow pins instead of only reporting them

### Changed
- apply rustfmt
- rustfmt command_runner.rs workspace liveness check
- agent-task: treat workspace file activity as provider liveness evidence

### Fixed
- disclose legacy secrets file migration on auth mutations
- skip provider rotation entries known to be over their usage cap
- contain deterministic gate process trees
- surface live cook phase/attempt/gate status while running
- recover default backend from live provider readiness
- seed per-worktree cargo targets instead of sharing one
- diff against merge-base instead of a moving branch tip
- keep the staged convergence decision warning-clean
- pin commit identity to the target remote's host policy on create
- skip entity matching for nested unrecognized subcommands
- pin differential baseline to merge-base, not moving tip
- elide large install scripts in unscoped config show
- surface admission readiness, not just connectivity
- distinguish presence-only readiness from live verification

## [0.362.0] - 2026-08-27

### Added
- give a doctor remediation a machine-runnable form
- report workflow action-pin staleness

### Fixed
- stop reading forwarded arguments as Homeboy's own
- reuse exact promotion gates

## [0.361.18] - 2026-08-27

### Fixed
- gate the resolver fixture target on test-support
- measure liveness from provider artifact activity
- refuse incomparable legacy baselines

## [0.361.17] - 2026-08-27

### Fixed
- bind retry ownership at reservation

## [0.361.16] - 2026-08-27

### Fixed
- recover queued retry runtime
- preserve retry child diagnostics
- initialize composed disclosure state
- disclose substantive Cook retries
- bound worktree path resolution

## [0.361.15] - 2026-08-26

### Fixed
- preserve head recovery source
- preserve live pending handoff
- trust immutable unpushed target

## [0.361.14] - 2026-08-26

### Changed
- Route loop supervision through Work jobs

### Fixed
- stage detached recovery from immutable SHA
- distinguish absent recovery releases

## [0.361.13] - 2026-08-26

### Changed
- share cook work job lifecycle
- migrate domain drivers to harness

### Fixed
- preserve queued provider liveness

## [0.361.12] - 2026-08-26

### Fixed
- count runtime progress as liveness
- recheck Cargo lock before removal
- preserve configured capability env

## [0.361.11] - 2026-08-26

### Changed
- complete provider lifecycle contract
- close provider capability surface
- unify mutation consumers
- unify resume path observation
- unify worktree creation
- unify direct creation
- migrate remaining inventory reads
- scope worktree fixture import
- route worktrees through providers
- expose provider inventory in CLI
- project provider worktrees
- unify worktree lifecycle
- unify worktree finalization
- unify worktree provisioning
- unify promotion worktree resolution
- add provider ownership contract

### Fixed
- preserve provider resolution errors
- honor shared target reserve pressure

## [0.361.10] - 2026-08-26

### Changed
- extract reconcile run helpers
- remove rolling findings residue

## [0.361.9] - 2026-08-26

### Changed
- exercise controller harness recovery
- add reusable driver handle harness

### Fixed
- consume retry launch token once
- repair release test regressions

## [0.361.8] - 2026-08-26

### Changed
- pin comparable differential baselines
- pin composite cancellation repair
- pin lazy differential baselines
- compare tests against live base
- isolate test sidecar producer

### Fixed
- register the required-gates ruleset scripts and refuse an empty gate declaration
- parse normalized failure aliases
- preserve wall timeout precedence
- bound silent providers by default

## [0.361.7] - 2026-08-26

### Changed
- persist explicit provider launch context

### Fixed
- admit non-repository build roots
- stop reporting a fully-read empty process scope as a possible escape
- accept inherited replacement proof
- derive the required-gates fixtures from the manifest so the terminal-verdict tests measure again
- maintain one rolling findings issue
- rebind pre-execution runtime

## [0.361.6] - 2026-08-26

### Changed
- isolate stdin snapshot fixture

### Fixed
- recover adopted candidate artifacts
- bound explicit repository resolution
- readmit pre-execution retries
- preserve pre-execution recovery
- repair handoff release gate
- recover pre-execution continuations
- Fix detached token routing for local Cook retries
- verify prepared artifact version

## [0.361.5] - 2026-08-25

### Fixed
- consume isolated test sidecars
- exclude environments from process status
- adopt clean unpushed cwd candidates

## [0.361.4] - 2026-08-25

### Fixed
- stream local setup progress
- reject empty detached handoffs
- recover idle stale daemon
- name the inventory rejection that invalidated runtime evidence

## [0.361.3] - 2026-08-25

### Fixed
- budget the from-source build like the phases beside it
- pass extension settings to packagers
- delete BaselineInconclusive instead of excusing a red candidate
- bound explicit repository resolution

## [0.361.2] - 2026-08-25

### Fixed
- carry the reason a baseline comparison could not conclude
- harden bounded pressure retention
- bypass sizing under disk pressure
- isolate cleanup deadlines
- bind preview lifecycle before replay

## [0.361.1] - 2026-08-25

### Changed
- emit line tables instead of full DWARF in dev and test builds
- default 89 test-side AgentTaskOutcome literals
- derive required-gate policy from one manifest
- bump the Homeboy Action and extension pins so Test evidence is attributable

### Fixed
- isolate worktree patch preservation
- normalize statvfs byte arithmetic
- use generic bounded hydration
- canonicalize provider worktrees
- construct WorktreeQueueCreateRow with its new failure field
- recover provider timeouts
- preserve Cook lifecycle metadata
- persist declared output runs
- make self doctor inspect composed registry
- preserve generated mutations through packaging
- bound default list projection
- preserve complete timeout candidate
- isolate timeout harvest index
- refresh stale admission state
- harden composer hydration
- preserve self-repair publication contract
- infer fanout default branch
- re-resolve recovered fanout worktrees
- compact blocked worktree evidence
- redact retained private gates
- align preview destination resolution
- bound composer hydration
- read command result artifacts under the name the writer emits
- bootstrap provider-owned self-repairs
- report worktree-provider effects and collapse repeated blockers
- resolve explicit Lab placement before Cook prep
- expose dangling-link repairs
- restore composed help fast path

## [0.361.0] - 2026-08-25

### Added
- adopt provider worktree tracker ownership

### Changed
- read durable aggregate through store

### Fixed
- restore Unix digest memo boundary
- surface causal provider failures
- converge initial lifecycle admission
- retain Cook gates in review promotion
- compose inspection flags and targets
- preserve preacceptance transport evidence

## [0.360.5] - 2026-08-25

### Changed
- compose typed capabilities through registry
- remove dead release payload insertion
- cover unsupported remote stat
- remove unreachable release insertion
- cache readiness for fast inventory

### Fixed
- restore the non-unix digest_memo_min_hash_time fallback
- make reverification commands explicit
- separate applied unverified outcomes
- scope local_path validation
- compile the digest memo guard on non-unix
- restore preview backend selection
- gate digest memo timer on Unix
- preflight manifest capabilities
- preserve release-asset identity
- harden remote content manifests
- pin RunnerWorkspaceSyncMode's wire string to its serde form

## [0.360.4] - 2026-08-25

### Changed
- pin JobStatus's wire string to its serde form
- seal the crate boundary and delete what rustc exposed
- collapse five twin report declarations onto two
- route capabilities from parsed preflight

### Fixed
- delete four unreachable variants from the durable subsystem enums
- stop collapsing recoverable runs into partial failure
- restore test fixtures corrupted by the visibility narrowing

## [0.360.3] - 2026-08-25

### Fixed
- stop memoizing a digest the filesystem clock cannot vouch for

## [0.360.2] - 2026-08-25

### Changed
- collapse dead ambient twins and narrow the agent_tasks facade
- triage the last twin-type clusters and unblock the extensions release
- follow lifecycle-bound preview replay
- seal the crate boundary so rustc can see inside it
- adapt composed route placement fixture
- resolve parsed command preflight once
- collapse two more twin types made visible by better type resolution
- drop 13 modules from the crate's public API
- narrow the facade to what actually leaves the crate
- collapse ContractDetail, and close out the twin-type backlog

### Fixed
- renew pre-provider Cook heartbeat
- bind runtime evidence to execution
- honor replay snapshot includes
- honor provider preview planning budgets
- require durable Lab acceptance identity
- inventory runner extensions before preflight
- emit runtime failure evidence
- bound pretty command output
- bound emitted command run envelopes
- bound emitted operational envelopes
- bound operational CLI output

## [0.360.1] - 2026-08-24

### Changed
- delete retry_with_force_and_metadata_in_store
- replace the glob re-exports with an explicit facade

### Fixed
- expand preview lifecycle placeholders
- repair resolver fixture and gate policy
- validate active worktree providers

## [0.360.0] - 2026-08-24

### Added
- detect twin type declarations

### Changed
- ParsedItem is GrammarItem, and always said so
- delete DeployTarget::parse and the test that outlived it
- light up agent_task_service and clear the crate
- seal the crate boundary and delete what rustc exposed
- collapse DeployConfig fixtures onto a test-only Default

### Fixed
- gate persist_workspace_terminal_authority to its caller's cfg
- seal replay archives without traversal
- document provider evidence declarations
- preserve evidence through clean preflight
- defer Lab replay identity to staging
- bind Lab replay transfer policy
- attest immutable Lab replay artifacts
- bind Lab replay staging identity
- align lifecycle replay admission
- revalidate retry replay under lineage lock
- bind retry replay admission to reservation
- validate retry replay before reservation
- keep batch status checks rooted

## [0.359.7] - 2026-08-24

### Changed
- one trace run record, because trace_runs assigns no column
- key both digest caches on one file identity
- drop trailing blank line left by probe removal in route.rs
- seal the crate boundary the facade only looked like it had
- light up agent_task_lifecycle for the dead-code lint
- declare the replay/minimize argument set once instead of three times
- seal the crate boundary so rustc can see inside it
- delete RawComponent and its two 44-field conversions
- light up agent_task_scheduler for the dead-code lint
- collapse the two projection twins onto their source types

### Fixed
- preserve legacy full-scope baselines
- route runner artifact promotion locally

## [0.359.6] - 2026-08-24

### Changed
- light up agent_task_provider for the dead-code lint
- give external_runtime_ids one derivation
- light up agent_task_promotion for the dead-code lint
- collapse RunRecord and StatusArgs fixtures onto Default
- light up agent_task_finalization for the dead-code lint
- format isolation assertion

### Fixed
- capture missing persisted base
- contain untimed SSH descendants
- persist Cook output bootstrap
- diagnose controller admission failures
- preserve provider selection state
- Fix explicit rig package boundaries
- materialize declared broker targets
- preflight provider model identity
- isolate terminal batch status stores

## [0.359.5] - 2026-08-24

### Changed
- light up agent_task_batch for the dead-code lint

## [0.359.4] - 2026-08-24

### Fixed
- retain controller runtime provenance in full status

## [0.359.3] - 2026-08-24

### Changed
- collapse two parallel-implementation clusters
- repair stale baseline fingerprint

### Fixed
- normalize task provider resolution
- validate and prune stale baseline rows
- reject invalid terminal evidence
- recognize registered linked extension sources
- break repeated pre-provider failures

## [0.359.2] - 2026-08-24

### Fixed
- bind candidate reconnect continuation

## [0.359.1] - 2026-08-24

### Fixed
- preserve controller agent task identity

## [0.359.0] - 2026-08-24

### Added
- compose Lab command routes

### Changed
- light up five stable crates for the dead-code lint

### Fixed
- revalidate compatibility before promotion
- canonicalize task lookup identity
- resolve task worktrees before deriving handles
- require authoritative refresh recovery
- reject unsupported composed Lab intent
- refresh composed Lab admission
- admit composed Lab routes
- route composed Lab commands

## [0.358.2] - 2026-08-24

### Fixed
- unify durable retry guidance

## [0.358.1] - 2026-08-24

### Changed
- include preflight result field
- gate shell rig recovery on Unix
- adapt rig source fixture to root contract
- cover durable transport failure evidence

### Fixed
- bound operational inventory output
- own remote descendants for untimed commands
- preflight runner extension manifests
- converge pinned source recovery
- bound finalization output
- preflight extension compatibility
- report zero required gates
- root rig source test fixtures
- reject escaping rig source links
- enforce rig directory authority
- preserve file rig source authority
- resolve relative rig sources in worktrees
- persist initial base transport failures
- recover Git preflight transport failures

## [0.358.0] - 2026-08-24

### Added
- retain external runtime storage

### Changed
- format baseline fallback
- cover daemon state child environment

### Fixed
- tolerate completed inventory early close
- fail closed when base measurement fails
- unify snapshot ignore manifests
- pin timed-out ensure reconciliation
- reject duplicate external storage items
- reconcile timed-out worktree ensure
- retain daemon state for child jobs
- bound external storage cleanup
- bound external storage planning
- bound external storage provider requests
- harden external storage retention
- compare changed scope to git base

## [0.357.2] - 2026-08-24

### Fixed
- export socket-safe temp aliases

## [0.357.1] - 2026-08-24

### Changed
- Preserve clean results through proc cleanup
- Isolate and bound external resolver fixtures
- Unify provider dispatchability verdicts
- Make dirty Cook recovery actionable

### Fixed
- dereference Homeboy Action pin

## [0.357.0] - 2026-08-23

### Fixed
- explain selector mismatches

## [0.356.0] - 2026-08-23

### Added
- declare CI cache contracts
- add hash-bound stage reuse evidence

### Changed
- unify release Cargo cache
- Isolate required-gates execution test policy
- compose triage as CLI capability

### Fixed
- report terminal outcome in progress
- prefer exact component slug
- recover Git preflight transport failures
- bind locked registry mutations to the lock's root
- require resume for unmaterialized admissions
- pin moving base snapshots
- give one promotion one observation store
- keep triage independent from CLI
- restore the homeboy-agents test build (#13164 regression)
- allocate attempt scratch under the durable root
- isolate portable resolver fixture target
- gate incompatible stable runtime
- defer gate remediation classification
- close the timeout leg of the provider-execution sequence
- give the scheduler one lifecycle store per run
- stop reporting an empty process scope as an escaped descendant
- stop counting foreign-owned /proc denials as scope discovery gaps
- restore bounded resolver fixture gate
- preserve clean producers with proc diagnostics
- restore the lab-runner non-test build (#13140 regression)
- bind cook retry and continuation claims to one home
- preserve terminal daemon report errors
- pin and converge provider base
- Fix fanout replay placement preservation
- exclude late snapshot context
- preserve component cwd during adoption

## [0.355.5] - 2026-08-23

### Changed
- use dev profile for release planning
- Restore missing managed worktrees

## [0.355.4] - 2026-08-23

### Changed
- unify daemon and broker job flow
- centralize vacuous test ownership
- Hydrate external CI failure diagnostics
- Separate attempt and Cook status scope
- Report effective transfer recursion
- format artifact promotion rooting test
- stop required status checks from blocking merges
- resolve HOME through the process-local override
- Supervise local Cook retries durably

### Fixed
- preserve substantive promotion recovery
- support reporting-only rulesets
- bound single preview admission
- validate replacement proof finalization
- execute manual finalization gates
- recover manual publication failures
- unify agent task model options
- preserve repository identity for providers
- aggregate duplicate required gate contexts
- quarantine publication drift
- preserve prepared cache ownership
- preserve recoverable candidate lineage
- preserve zero-execution retry budget
- reject unpushed manual preflight
- validate PR base branches early
- preserve explicit Lab placement
- distinguish missing selection from readiness
- preserve replacement candidate scope
- synchronize tunnel durability failure
- converge unleased recovery
- surface provider failure evidence
- report unresolved preview planning

## [0.355.3] - 2026-08-23

### Fixed
- bound full agent task evidence
- share one store across directory-child promotion

## [0.355.2] - 2026-08-23

### Changed
- open one observation store per HTTP request
- open one observation store per `runs` invocation

### Fixed
- run `runner exec` against one observation store
- reconcile runner-exec recovery through one store
- persist resolved provider model provenance
- recover orphaned retry replacements
- preserve reconcile preflight evidence

## [0.355.1] - 2026-08-23

### Fixed
- bind ruleset preflight to Actions
- audit required gates ruleset drift
- restore nextest shard parallelism
- preserve pre-provider ownership
- reap descendants before stream drain
- preserve tracked nested build sources
- return snapshot stability failure
- stabilize snapshot manifests

## [0.355.0] - 2026-08-23

### Added
- report recursive copy progress

### Changed
- cover nested provider cwd attestation
- root controller admission and gate the ambient path
- root the rig spec loader — production reaches zero
- give rig state its root at construction
- root the rig install and source-metadata writers
- root the stack registry and the rig lease store
- ratchet module-level dead_code suppression downward
- tolerate concurrent fixture startup
- drop the last two imports orphaned by the deleted doc tests
- clear the second-order dead code and dead re-exports
- delete the dead code the narrowing exposed
- delete leaf dead code and collapse three default-arg shims
- narrow visibility so rustc can see inside the commands module

### Fixed
- retain workspace validation phases
- sync directory contents with scp
- distinguish prompt evidence paths
- attest root for component execution
- normalize stdin prompt markers
- carry stdin snapshots as literals
- resolve stale remote bases
- require extensions for advanced test modes
- bound successful operator output
- retain named worktree identity
- preflight test capability before admission
- inherit canonical worktree settings
- converge pinned worktree destinations
- select the deployment target explicitly
- preserve scheduler workspace root
- preserve terminal handoff classification
- classify terminal detached handoffs
- recover detached daemon preflight
- classify prompt evidence paths
- reject stale destination bases
- snapshot stdin prompts at ingress
- retain provider timeout evidence
- preserve declared tracker state
- authenticate promoted destinations
- protect active controller binaries
- persist deferred cleanup atomically
- guide missing backend selection
- align gates with component cwd
- resolve prompt files before evidence validation
- retain runner job context
- retain diagnostics after cancellation
- reattest Lab baseline workspaces
- stage root-anchored snapshot excludes
- bound unrelated cleanup evidence
- clarify Lab binary diagnostics
- persist provider lifecycle intent
- adopt explicit prepared worktrees
- distinguish prompt prose from evidence paths
- pin dry-run replay identities
- extend review form timeout
- persist unmaterialized runner admission

## [0.354.2] - 2026-08-22

### Changed
- model fail-closed procfs cleanup

### Fixed
- compare Test candidates to base
- keep default prompt path-neutral
- converge concurrent startup waits

## [0.354.1] - 2026-08-22

### Fixed
- report durable detached admission
- ensure typed provider misses
- select explicit artifact version targets

## [0.354.0] - 2026-08-22

### Added
- publish validation and action eligibility
- wire local differential baseline proof

### Fixed
- root cook recipe safety checks
- preserve gate evidence ownership
- require protected reconcile approval
- close manual ruleset reconcile bypasses
- expose durable staging progress
- classify compact lab result outcomes
- expose safe notification route resolution

## [0.353.1] - 2026-08-22

### Fixed
- bound authoritative workspace lookup
- serialize observation WAL initialization
- scope bare doctor repairs
- remove unused command import
- gate ruleset convergence on green main
- fence planned runner publication
- restore warning-clean lab runner build

## [0.353.0] - 2026-08-22

### Changed
- format daemon control imports
- Revert "fix(ci): converge required gates ruleset"
- bound short deadline provider resolve
- cover persistent resolve timeout recovery
- remove blanket dead_code suppression and delete what it hid
- root the recipe freeze boundary
- free two tests the rooted admission unblocked
- let the controller admission follow the store's root
- give every controller-runtime entry point a rooted form
- clear the last dead items, one verified name at a time
- delete test-only functions and the tests that call them
- delete pass-through shims, point tests at the real entry
- stop suppressing dead_code and delete what it finds

### Fixed
- reconcile live Cook ownership during upgrade admission
- lease isolated source build output
- admit verified source upgrade targets
- reject bypassable required gates
- preserve private upload admission
- isolate daemon projection test state
- repair main after the dead_code suppression removals
- remove unused evidence alias helper
- rearm local placement admission
- restore legacy deferred provision
- bound watch and prompt parsing
- stabilize runtime overlay snapshots
- bound provider resolve by deadline
- keep evidence aliases warning-clean
- dispatch materialized provider workspace
- preserve compatible Cargo lease
- preflight and isolate evidence uploads
- bind projected evidence prompt paths
- harden chunk upload lifecycle
- harden provider evidence paths
- project detached reverse broker terminal state
- bind provider evidence admission
- plan issue-derived preview workspaces
- harden chunk evidence uploads
- bootstrap target admission recovery
- bound component list inventory
- select providers from project targets
- rewrite macOS evidence path aliases
- honor local continuation placement
- persist deferred workspace provision
- bound chunked evidence uploads
- reject merged unpushed candidates
- stream provider evidence handoff
- tighten provider evidence aliases
- stream bounded provider artifacts
- mirror evidence into the home holding the run's lease
- admit macOS provider evidence aliases
- normalize repository identity
- unify candidate inventory projections
- drop the contract scenario a stale branch resurrected
- detect rig service implementation instead of the word for it
- authorize runner artifact paths against the store's root
- restore the admission lock entry point as test-only scaffolding
- complete command output fixtures
- root the run observer's store at the rig entry points
- bound inline stdin cleanup
- supervise untimed child output
- distinguish unstarted commands
- preserve wait observation failures
- report lost transport observation
- bound raw output artifacts
- retain typed raw transport state
- flush raw output before terminal phases

## [0.352.0] - 2026-08-22

### Added
- compare patch candidates
- stream durable progress

### Changed
- reuse compatible Cargo targets
- remove blanket dead_code suppression from commands and command_contract
- run the gate-build binary in prepare and host instead of rebuilding
- drop the Intel macOS target and the duplicate release preflight build
- cover merge candidate finalization recovery
- root the controller-runtime admission lock
- delete 13 ambient wrappers nothing called

### Fixed
- retry transient worktree provider resolves
- preserve detached handoff output parity
- update two readiness tests to the fenced-recovery contract
- sync directory contents into destination
- reenter owned promoted candidates
- keep failure recording rooted
- infer repository base
- scope agent task review evidence
- converge recovered candidates early
- reject octopus candidates at finalization
- require merge proof at finalization
- finalize verified existing candidates on recovery
- bind merge adoption to verified base
- adopt verified-base merge candidates
- recover verified no-change cooks
- finalize reviewed existing candidates
- resolve startup recovery roots at the CLI boundary
- require terminal gates execution verdict
- carry the caller's roots into the lease heartbeat
- fence recovery on ownership proof
- expose placement in compact help

## [0.351.3] - 2026-08-21

### Changed
- root sync_workspace and the runner lookup under it
- drop orphaned context_paths module
- root the two failure recorders exec_lab_context left behind
- cover legacy authority fallback

### Fixed
- bound fanout dry-run phases
- preserve fanout worktree provider authority
- report preview placement admission
- preserve authority provider compatibility

## [0.351.2] - 2026-08-21

### Changed
- root exec_lab_context

## [0.351.1] - 2026-08-21

### Changed
- narrow 51 exports the audit found unreferenced across files
- delete six exports the newly-unblocked audit found dead
- give every rooted sibling its ambient twin's visibility
- root three staging and hydration callers
- collapse the last two test-only wrapper pairs

### Fixed
- prune the stale baseline row blocking every audit run
- repoint stale baseline row and guard it in PR CI
- preserve recovery placement
- report Cook publication outcome
- quarantine leaked fixture records
- prioritize blocking daemon evidence
- preserve unknown runner ownership
- recover orphaned runner generations

## [0.351.0] - 2026-08-21

### Added
- verify replacement gates in one command

### Changed
- collapse five more wrapper pairs

### Fixed
- preserve fail-closed containment after main merge
- make candidate shard failures deterministic
- make runtime cleanup contention actionable
- diagnose the current lifecycle denial
- align historical continuation preflight
- emit exact Cargo gate recovery

## [0.350.37] - 2026-08-21

### Changed
- root the reconciler and collapse three pairs
- share one store across the foreground exec lease
- open the store against roots the caller already resolved
- split WebSocket ingress modules
- Support WebSockets through preview ingress
- Reject dirty manual-finalization preflights

### Fixed
- Fix Cook provider model resolution
- fall back locally on late runner identity drift
- converge foreground terminal provider failures
- converge registered remote worktrees
- return executable recovery choices
- bypass runtime sealing for preview
- make provider terminalization idempotent
- detach Lab-routed coordinators
- bind controller source provenance
- consume reconciled refresh admission

## [0.350.36] - 2026-08-21

### Changed
- collapse three more pairs and root their CLI callers
- collapse four more lifecycle_ops wrapper pairs

## [0.350.35] - 2026-08-21

### Changed
- collapse four more lifecycle_ops wrapper pairs
- align full runner status contract
- resolve once per linked-extension group, not per member
- pin Homeboy Action v2.14.4
- preserve terminal runtime evidence
- stabilize portable command contracts
- expose portable shard failures
- contain startup background work
- remove shard-sensitive fixture races
- allow portable contract tests to complete
- align archive fixtures with runtime contracts
- isolate Linux prune process probes
- expose prune liveness failures
- bound archived test replay
- pin one-time archive replay
- pin repaired test tooling

### Fixed
- resolve explicit promotion paths through providers
- keep mirrored lifecycle on injected roots
- preserve current contracts in archive replay
- import Linux daemon deadline clock
- close Linux archive replay failures
- repair bounded archive replay failures

## [0.350.34] - 2026-08-21

### Changed
- take the artifact root from the store the records land in

## [0.350.33] - 2026-08-21

### Changed
- take one root for every lock a trace run acquires
- free the operation-record tests from with_isolated_home
- collapse three lifecycle_ops wrapper pairs
- delete three more dead ambient wrappers the first scan missed
- derive the materialization cache root from the store

### Fixed
- Fix remaining red-main test failures
- locate terminal retention paths in the store's own home

## [0.350.32] - 2026-08-21

### Changed
- free the deploy lifecycle round-trip from with_isolated_home
- index artifacts against the store's own root
- root the deploy receipt store

## [0.350.31] - 2026-08-21

### Fixed
- an unreaped tunnel reads as live, and a fixture inherits the host's default branch

## [0.350.30] - 2026-08-21

### Changed
- delete five dead ambient path wrappers
- Root the agent-task status read
- delete the retry wrappers the rooted boundary orphaned
- make prune failures say why the scan withheld a workspace
- delete the dead private-batch-plan dir wrapper
- root the deferred-workload worker path

### Fixed
- stop one fat process withholding every prunable workspace
- two deterministic red-main failures with environment-shaped causes

## [0.350.29] - 2026-08-21

### Changed
- give OperationRecordStore its root
- thread PathRoots from the release boundary

### Fixed
- declare a digest for every asset in the recovery manifest

## [0.350.28] - 2026-08-20

### Fixed
- three root causes behind red main

## [0.350.27] - 2026-08-20

### Changed
- root the Cook retry boundary

### Fixed
- scope checksum coverage to the assets cargo-dist checksums

## [0.350.26] - 2026-08-20

### Changed
- root the detached-Cook handoff protocol
- root the terminal-notification claim protocol

## [0.350.25] - 2026-08-20

### Changed
- root the Cook spine's remaining ambient reads
- stop the durable failure report splitting its roots
- collapse the run_cook variant family into CookContext
- delete the ambient store wrappers nobody calls
- erase the executor type parameter

### Fixed
- compact recovered attempt worktrees

## [0.350.24] - 2026-08-19

### Fixed
- serialize nextest shard replay until the shared stores take roots

## [0.350.23] - 2026-08-19

### Changed
- root the cook-recipe tests and delete their ambient wrappers
- root the deferred-workload tests and delete their ambient wrappers

## [0.350.22] - 2026-08-19

### Changed
- use explicit lifecycle store

### Fixed
- make bounded status explicit
- bound full status details
- project detached Cook materialization
- derive status capabilities globally
- separate local placement status
- persist explicit transport rejections
- classify terminal transport rejections

## [0.350.21] - 2026-08-19

### Changed
- root Cook selection-required metadata
- delete the ambient twins nothing calls anymore

### Fixed
- retain timeout candidates after rotation failure

## [0.350.20] - 2026-08-19

### Changed
- revert the pending-handoff migration the full suite caught

## [0.350.19] - 2026-08-19

### Changed
- revert the seven mark_running migrations that broke main

## [0.350.18] - 2026-08-19

### Changed
- stop the rooted offload tests reaching the operator's runtime store
- root submit_and_persist tests in an injected store
- root 5 handoff_and_proxy transport-proxy tests in an injected store
- root the transport-proxy snapshot reconcile in an injected store

## [0.350.17] - 2026-08-19

### Changed
- root 12 status_and_recovery tests in an injected store
- root 20 handoff/proxy tests in an injected lifecycle store
- root 17 terminal_and_reconcile tests in an injected store
- root transport-proxy recovery and reconcile in a store

### Fixed
- elect initial recipe ownership
- bind failures to materialization
- verify materialized failure ownership

## [0.350.16] - 2026-08-19

### Changed
- root the Lab offload entry points in a store
- root logs, record health, and aggregate source in a store
- root the terminal runner-result projection
- root the active Lab handoff reconciliation scan

### Fixed
- retain materialization failure status
- preserve pre-execution failures

## [0.350.15] - 2026-08-18

### Changed
- stabilize archive fixtures

### Fixed
- preserve archive replay process contracts

## [0.350.14] - 2026-08-18

### Changed
- root four continuation tests on an injected recipe store
- root status_and_recovery lifecycle tests on an injected store
- root four cook tests on an injected lifecycle store
- root terminal_and_reconcile lifecycle tests on an injected store
- root the direct-import artifact conflict test on an injected store
- root five handoff_and_proxy tests on an injected store
- root agent_task_lifecycle::status on an injected store

### Fixed
- import the rooted siblings the cook tests call

## [0.350.13] - 2026-08-18

### Changed
- clarify controller-owned gates
- root the cancel_run spine and LabHandoffLock together
- give admission_status a rooted _at sibling

### Fixed
- preserve stdin through timed commands
- keep local recovery idempotent
- report partial disconnect failures

## [0.350.12] - 2026-08-18

### Changed
- root the status read's reconciliation leaves on one store
- root the injectable half of the evidence mirror tests
- root the completed-run evidence test in an explicit store
- root Cook's adoption-target tests on explicit stores
- root the store tests instead of mutating the process home
- root five status_and_recovery tests in an explicit store
- root two terminal_and_reconcile tests in an explicit store

## [0.350.11] - 2026-08-18

### Changed
- give the extension and component stores rooted siblings
- root the notify outbox, invocation lease, and child records
- root the ConfigEntity hooks and the mutating CRUD

## [0.350.10] - 2026-08-17

### Changed
- root the recorded-artifact provider chain
- bind workspace-claim leases to the authority that issued them
- root ConfigEntity path resolution and the generic CRUD it feeds
- root the release, deploy, rig, and tunnel filesystem reaches
- root ObservationStore on injected PathRoots
- root homeboy-core's filesystem reaches through PathRoots
- root the authority gates that resolved a home twice
- give every derived resolver a root-taking sibling
- inject filesystem roots at the CLI command boundary
- root the separable path reaches in audit + extension
- root the crate's ambient filesystem reaches
- root the batch side's lifecycle reaches
- use the scoped duplication path in the engine
- give the lifecycle read surface explicit stores

### Fixed
- update the test callers of the renamed prepare
- restore nextest shard parallelism

## [0.350.9] - 2026-08-16

### Changed
- root Cook lifecycle write callers
- give the run re-entry family explicit stores
- catch rooted siblings that reach ambient store state
- give run-outcome recording explicit stores

### Fixed
- trust durable review verification
- preserve attached local execution

## [0.350.8] - 2026-08-16

### Changed
- give the detached-handoff cluster explicit stores
- align rooted recipe failure status
- align baseline fixtures
- bound archived test replay
- pin one-time archive replay
- pin repaired test tooling
- root Cook handoff fence reads
- give the run-claim family explicit stores
- root Cook scratch capacity

### Fixed
- isolate baseline fixtures
- repair runner lifecycle baseline
- align process lifecycle baseline
- validate reconstructed Cook workspace
- repair bounded archive replay failures
- bind deferred provisioning to lifecycle store
- preserve durable Cook entry contracts

## [0.350.7] - 2026-08-16

### Changed
- give the Cook write family explicit stores

## [0.350.6] - 2026-08-16

### Changed
- root reserved handoff cancellation

## [0.350.5] - 2026-08-16

### Changed
- root candidate adoption lifecycle stores
- root adoption finalization and shrink the allowlist
- close the mixed-store class and pin it shut
- root Cook promotion in paired stores
- seed the duplication family from the changed scope
- run detectors concurrently and report where the time went

### Fixed
- stop shadowing the injected lifecycle store in the reported wrapper
- bind daemon authority before execution

## [0.350.4] - 2026-08-15

### Changed
- let the Cook spine take its lifecycle store
- fail a run that skipped its required gates
- wire Cook progress to the rooted recorder
- root the Cook progress recorder

### Fixed
- make cancel report honestly and bound its wait
- stop reporting a cook with no PR as succeeded
- warn when an attached local cook owns its provider tree
- sweep every declared backend when no --backend is given
- name and echo the provider timeout budget

## [0.350.3] - 2026-08-15

### Changed
- migrate Cook onto paired stores
- pair Cook pre-execution stores
- root batch and fanout stores
- root Cook mutation validation stores
- root Cook finalization stores

### Fixed
- keep targeted component resolution bounded
- preserve pending runner authority
- repair action pin fixture
- bound preview placement argv
- restore parallel hermetic shards
- enforce admitted timeout literals
- align test timeouts with capacity SLO
- direct Cook provider help to full reference

## [0.350.2] - 2026-08-15

### Changed
- root Cook promotion stores

### Fixed
- clear stale planned handoffs

## [0.350.1] - 2026-08-15

### Changed
- root local Cook execution
- root Cook follow-up stores
- align dry-run reference contracts
- isolate CI admission cases
- root Cook interruption claims

### Fixed
- preserve planned runner handoffs
- preserve pending runner ownership
- bound fanout dry-run planning
- refresh stale admission inventory

## [0.350.0] - 2026-08-15

### Fixed
- guard source promotion CAS
- reject stale controller daemons

## [0.349.0] - 2026-08-15

### Added
- add unified active projection

### Changed
- root Cook adoption recovery
- exercise fd spawn race through executor
- cover verified workspace spawn race
- follow canonical handoff status
- root Cook recipe recovery
- bind Cook preparation stores
- isolate scratch cleanup storage
- inject scratch cleanup observations

### Fixed
- bound encoded source transfers
- bind staged execution to workspace fd
- verify staged workspace authority
- stage oversized git sources by authority
- preserve healthy preflight admission
- protect active fanout admission
- bound stalled fanout admission
- mark busy terminal observations stale
- bound observation status reads
- tolerate transient runner metadata
- version source package checks
- diagnose source package limits
- avoid recursive local supervision
- coalesce dry-run planning
- scope lab doctor provider readiness
- preserve Cook attempts before provider start
- admit ready default Lab Cook runner
- diagnose runner cancellations
- bind direct runner snapshots
- exhaust observation identity pages
- bound all compact enrichments
- include global preview replay flags
- preflight injected provider catalog
- exhaust terminal identity scans
- enforce compact output budget
- derive preview replay units from clap
- align provider readiness route
- restore filtered collector compatibility
- bound promotion recovery projections
- make cook preview replay safe
- resolve default provider readiness
- retain joined projections for identity filters
- bound compact recovery actions
- harden cook preview isolation
- filter active projection at sources
- add compact cook preview
- reconcile detached child admission leases
- expire unattached child admissions
- expire unattached detached admissions
- persist detached admission before daemon startup
- resolve explicit projects before inventory
- allow registry publication opt-out
- rate limit build progress
- report component build progress

## [0.348.9] - 2026-08-15

### Changed
- isolate scratch allocation fixtures

### Fixed
- parse daemon capability envelope
- supervise automatic local Cook

## [0.348.8] - 2026-08-14

### Fixed
- admit exact source in strict mode
- derive identity from exact daemon bytes

## [0.348.7] - 2026-08-14

### Changed
- isolate batch status fixtures
- inject batch lifecycle stores
- bind batch coordinator fixtures to store

### Fixed
- reuse hash-bound capability evidence
- persist rotated candidate version
- project inventory environment
- parse ps environment after state dir

## [0.348.6] - 2026-08-14

### Fixed
- isolate inventory producer scope
- preserve prepared binary identity
- report inventory rejection stage
- preserve exact notes across recovery
- recover candidate stores from procfs

## [0.348.5] - 2026-08-14

### Fixed
- honor explicit candidate reconciliation

## [0.348.4] - 2026-08-14

### Fixed
- isolate refresh artifact persistence
- bound refresh output

## [0.348.3] - 2026-08-14

### Changed
- avoid replay fixture deadlock
- bind harvest artifacts to scratch
- bind prompt store root
- isolate policy sources
- bind scheduler storage roots

### Fixed
- converge disconnected refresh reconnect
- bound connect failure evidence
- rebind replacement replay identity
- preserve cross-platform admission fencing
- reconcile unleased candidates safely

## [0.348.2] - 2026-08-14

### Changed
- isolate backend policy selection
- isolate artifact finalization roots
- isolate secret source fixtures
- use typed runtime discovery fixtures

## [0.348.1] - 2026-08-14

### Fixed
- accept both prose shapes in the AI review form

## [0.348.0] - 2026-08-14

### Added
- support explicit remote cwd

### Changed
- isolate credential readiness fixtures
- cover pending handoff discovery

### Fixed
- restore provider fixture compilation
- assert the status label the summary actually renders
- preserve detached materialization handoff
- isolate lifecycle opens from artifact maintenance
- bootstrap refresh over diagnostic SSH
- derive child test names so a module move cannot silently disarm them

## [0.347.1] - 2026-08-14

### Changed
- remove ambient home isolation
- parallelize ref materialization

### Fixed
- let the inventory profile own which runners are legal
- bound health probes
- bound provider commands
- keep explicit cwd authoritative

## [0.347.0] - 2026-08-14

### Changed
- lower the suppression ceiling to the actual 1129
- root materialized failure records

### Fixed
- unify admission observations
- bound changed-since terminal output

## [0.346.0] - 2026-08-14

### Added
- give the inventory contract an extension seam

### Changed
- materialize attempts with explicit stores

### Fixed
- keep the macOS checksum step within bash 3.2
- keep the hermetic temp root outside the repository, and unbusy two fixtures
- let an exact-ref deploy assert the version it expects to install
- canonicalize continuation commands

## [0.345.5] - 2026-08-14

### Changed
- root plan submission
- root record authority stores
- make the changed-scope cap fixture select the files it claims to
- add explicit storage roots
- support rooted lock domains

### Fixed
- match a drift symbol the way it was extracted
- cap oversized changed-scope test selections before execution
- preserve Linux lifecycle contracts
- bind approved check waivers to the readiness gate
- assert the rig toolchain PATH contract instead of a borrowed provider
- restore current-main integration contracts

## [0.345.4] - 2026-08-13

### Fixed
- repair the gate-layer measurement registry and close the action-pin hole
- give hermetic tests an executable temp root instead of unsetting TMPDIR

## [0.345.3] - 2026-08-13

### Changed
- thread recipe store through execution

## [0.345.2] - 2026-08-13

### Changed
- bind recipe mutations to stores
- bind continuation claims to stores

### Fixed
- open a shell for interactive project SSH instead of exiting after cd
- fail closed instead of silently destroying a remote file on write

## [0.345.1] - 2026-08-13

### Changed
- exercise strict checksum parser
- inject cook storage roots
- cargo fmt the announce manifest fixture write
- consolidate CLI integration targets

### Fixed
- resolve GitHub releases by apiUrl instead of databaseId
- enforce monotonic recovery guidance
- bound doctor SSH fallback
- honor explicit candidate state dirs
- refresh Lab admission before refusal
- fail blocked recover outcomes
- validate installer archive members
- clarify reconciliation ownership contracts
- scope reconcile refreshes
- separate required and allowed asset contracts in release recovery
- canonicalize checksum sidecars
- use cargo-dist archive layout in installer
- report reconcile convergence outcome
- refresh capabilities after doctor

## [0.345.0] - 2026-08-13

### Added
- classify immediate provider failures
- follow status changes
- provide candidate controller continuation

### Changed
- restore rustfmt cleanliness
- copy build script dependency
- Recover Cook artifact-selection failures
- Report canonical self command identity
- cover private gate defaults
- format targeted lookup tests
- format pinned route discovery
- format bounded lookup changes
- format latest list test
- format notification route discovery
- isolate macOS candidate artifact dispatch
- add opt-in macOS candidate build

### Fixed
- reconcile canonical recovery gates
- restore merged test compilation
- own parsed Cook status state
- expose provider failure result to tests
- expose provider failure classifier to tests
- restore workspace compile
- reconcile merged provider readiness
- restore provider readiness compilation
- materialize zero-scope inventory
- gate detached acceptance
- canonicalize completion recovery
- ignore candidate test archive
- preserve widened inventory provenance
- fence refresh promotion repairs
- skip clean nextest runner grace
- avoid duplicate nextest test wrapper
- adopt clean issue-owned unpushed worktrees
- regenerate CLI reference metadata
- refresh generated CLI reference
- scope fanout queue dispatch
- verify refresh topology convergence
- preserve managed select authority
- separate freshness from compatibility
- guard targeted component test environment
- preserve targeted component fallbacks
- complete filtered latest discovery
- preserve targeted component precedence
- resolve routes in pinned runtime
- report bounded repository metadata probes
- bound Cook component identity lookup
- bound ambient route discovery
- add latest list filter
- converge peer session recovery

## [0.344.0] - 2026-08-13

### Added
- project bounded provider evidence

### Fixed
- skip empty evidence transfer
- project fanout admission lifecycle
- retain claimed fanout coordinator
- persist fanout admission state

## [0.343.0] - 2026-08-13

### Added
- add independent convergence

### Changed
- Select canonical Cook patch artifacts
- stabilize convergence coverage

### Fixed
- Fix controller upgrade admission convergence
- reconcile exact Cook records
- retain producing model evidence
- supervise local provider execution
- bootstrap candidate admission

## [0.342.3] - 2026-08-13

### Changed
- own the fixture warmth a digest count depends on
- Refresh CLI command reference
- Accept file-backed Cook verification gates
- Recover recipe-only Cook lifecycles
- Validate Cook gate command contracts

### Fixed
- prune stale observe fingerprint
- render workspace owner repairs

## [0.342.2] - 2026-08-13

### Fixed
- prove pin identity by digest instead of executing it

## [0.342.1] - 2026-08-13

### Changed
- repin Test to homeboy-action v2.11.26
- repin Test to homeboy-action v2.11.24

## [0.342.0] - 2026-08-12

### Added
- expose recipe provider inventory

### Fixed
- trust provider-owned task workspace
- scope reconcile progress to operation
- report reconcile admission outcome
- complete runner status test fixtures
- reuse configured binary identity evidence
- exclude shared asset roots

## [0.341.3] - 2026-08-12

### Changed
- Preserve provider lifecycle for fanout worktrees
- repin Test to homeboy-action v2.11.23

### Fixed
- retain recovery verification evidence
- fail blocked recovery outcomes
- reuse the canonical release asset for exact tag refs
- report absent component checkouts in project-wide deploy --check

## [0.341.2] - 2026-08-12

### Changed
- serialize Cargo fixture environment
- retrigger candidate checks
- format after main merge

### Fixed
- recognize zombie descendants as exited
- reject malformed provider declarations without the agent-task layer
- infer quiet Cargo selection
- restore fixture Cargo home
- evidence exact Cargo gate selection

## [0.341.1] - 2026-08-12

### Fixed
- restore scoped GitHub attribution
- preserve safe Rust cache symlinks
- never suggest an unrunnable extension recovery command

## [0.341.0] - 2026-08-12

### Changed
- refresh bounded output fixtures

### Fixed
- align durable reconnect probes
- bound default evidence output
- verify tunnel durability before connect

## [0.340.0] - 2026-08-12

### Added
- extract OpenCode runtime progress

### Changed
- apply workspace rustfmt
- give the snapshot-notes fixture a repo-local git identity
- restore rustfmt compliance on main
- format runtime evidence hydration
- format cargo target evidence
- format cook recovery tests
- make the Test gate declaration real and verify action pins are commits
- reuse managed Cargo target stores
- reap cancelled route test processes
- cover trace observe contract
- materialize runner cleanup provenance
- repin Test to homeboy-action v2.11.22

### Fixed
- reconcile source version drift
- contain failed SSH forward groups
- verify effective SSH forward transport
- own persistent SSH forwards
- reconcile runner tunnel rebase
- resolve loopback transport ownership
- admit loopback direct runners without tunnels
- coordinate compatible auto-connect handoffs
- connect runners in process for offload
- verify tunnel ownership before admission
- require complete daemon health evidence
- verify daemon health before admission
- probe jobs after auto-connect
- preserve verified auto-connect admission
- Fix runner tunnel ownership and auto-connect
- repair completion CI contracts
- deduplicate finalized executor artifacts
- separate candidate and PR completion
- preserve AI disclosure provenance
- fork after checkpoint mismatch
- preserve promotion I/O diagnostics
- admit healthy local auto placement when Lab disconnects
- persist attempt dispatcher recipes
- plan absent worktrees in dry runs
- declare attempt publication capability
- classify merged CI cancellations as superseded

## [0.339.0] - 2026-08-12

### Added
- execute extension readiness commands
- add extension-owned recipe providers

### Changed
- pin the dereferenced v2.11.21 commit, not the annotated tag object
- repin Test reconciliation to homeboy-action v2.11.21
- centralize run artifact loading
- absorb report projections
- absorb passive observation

### Fixed
- bound startup discovery probes
- retry transient path lookup timeouts
- persist exec attempts before handoff
- capture tunnel ownership before readiness
- use hydrated Rust toolchain

## [0.338.0] - 2026-08-12

### Fixed
- reuse key-authenticated runner sessions

## [0.337.0] - 2026-08-12

### Added
- rename --apply to --confirm-dangerous

### Changed
- consolidate command descriptors
- bind no-op provider to changed source
- repair dispatch fixtures three later changes invalidated
- budget public URL probes
- cargo fmt
- Use liveness evidence for upgrade admission

### Fixed
- make worker ownership provable and reconcilable
- permit contracted local Lab outcomes
- route local Lab fallbacks without runner
- negotiate daemon recovery from typed capabilities instead of help text
- bound stale summaries and follow-up actions

## [0.336.1] - 2026-08-11

### Changed
- order active retention fixture

### Fixed
- isolate standard temp roots
- preserve active checkout remediation
- clear inherited runtime temp from tests
- apply hermetic test environment in ci
- isolate nextest child environments
- make retention ownership portable
- retain absent cargo target fixture evidence
- share automatic artifact retention admission
- single-flight pressured artifact retention
- report local cargo target self-checks
- preserve complete daemon recovery plans
- inherit managed cargo targets for gates
- admit component output under capacity pressure
- share cargo targets across compatible worktrees
- declare shared cargo targets for gates
- scale retention admission to filesystem
- lease shared cargo targets for component scripts
- retry without missing labels
- admit cargo targets through bounded retention
- Fix shadowed install update diagnostics

## [0.336.0] - 2026-08-11

### Added
- report ignored link exclusions
- split worktree identity and safety attestation
- add sealed package check

### Changed
- align refreshed candidate contracts
- accept durable detached cook handoff
- cover exclusion bound
- consume fixed shard aggregation

### Fixed
- preserve Cook cwd authority in reverse handoff
- gate legacy scanner path on Unix
- preserve Cook timeout and identity contracts
- resolve self artifacts from shared targets
- validate managed cwd continuations
- validate immediate Cook provider repository
- reject inactive cwd worktree handles
- compile sealed staging on Windows
- preserve non-Unix target reclaimability
- validate split worktree identity claims
- make sealed extraction retry safe
- restore durable runtime contracts
- traverse sealed sources by descriptor
- probe split worktree providers by ownership
- preserve repo-only Cook compatibility
- probe Cargo locks without path races
- pin split worktree attestation identity
- halt blocked package scans
- bind repo-only Cook workspace identity
- harden sealed source package scanning
- protect cross-target Cargo builds
- keep unadmitted commands local
- preserve explicit cwd authority
- preserve safe sealed package symlinks
- reclaim local Cargo target caches
- bound status latency
- execute Cook retries exactly once
- preserve Cook controller diagnostics
- preserve admitted Lab placement
- restore post-integration contracts

## [0.335.4] - 2026-08-11

### Changed
- canonicalize provider workspace fixture

### Fixed
- reject zero artifact limit
- persist resolver timeout failures safely
- omit continuation after convergence
- defer timed-out worktree resolution
- report terminal Cook liveness
- preserve exact Cook execution accounting

## [0.335.3] - 2026-08-11

### Fixed
- stabilize stale generation owner selection
- refresh stale control-plane env
- share remote authority snapshot

## [0.335.2] - 2026-08-10

### Fixed
- preserve nested runner lifecycle records

## [0.335.1] - 2026-08-09

### Changed
- pin Test workflow bootstrap baseline
- cover bounded selection artifact fallback
- inventory provider regression
- enable differential Test gating [AI: openai/gpt-5.6-sol via OpenCode]
- require provider fixability summary

### Fixed
- publish validated inventory safely [AI: openai/gpt-5.6-sol via OpenCode]
- refresh managed runner slots
- gate inventory producer path on Unix [AI: openai/gpt-5.6-terra via OpenCode]
- cfg-gate Unix inventory evidence [AI: openai/gpt-5.6-terra via OpenCode]
- normalize workspace fingerprint newlines [AI: openai/gpt-5.6-terra via OpenCode; matched Python universal-newline hashing]
- bind inventory to selected runner
- verify inventory provenance by dirfd [AI: openai/gpt-5.6-terra via OpenCode; implemented Rust producer parity and race hardening]
- bind inventory evidence provenance [AI: openai/gpt-5.6-terra via OpenCode; implemented reviewed inventory evidence hardening]
- require validated inventory-only evidence
- version Rust selection artifact contract
- materialize bounded Rust selection
- union changed Rust test identities
- relocate fixability provider integration test

## [0.335.0] - 2026-08-09

### Added
- make binary identity discoverable
- hydrate cold runners from sealed dependency packages
- build dev snapshots natively over SSH [AI: OpenAI gpt-5.6-sol via OpenCode]
- type portable readiness handoff
- retain lab readiness evidence
- offload portable preflight gates
- bind readiness evidence to source
- federate runner-resident records and delete the prose apology
- project cook status onto the canonical lifecycle vocabulary, and keep failures structured
- add GET /agent-task/runs/:id as a pure read
- let extensions resolve routes
- drive the notification outbox, reconciliation and controller waits from a tick
- make the detached local fanout a daemon-owned controller job
- make the detached local cook a daemon-owned controller job

### Changed
- Revert "fix(release): reconcile stranded draft assets"
- Revert "fix(release): fail closed recovery asset reconciliation [AI: OpenAI gpt-5.6-terra via OpenCode; hardened rebuilt draft asset digest reconciliation and validation]"
- Revert "test(release): exercise recovery asset reconciliation [AI: OpenAI gpt-5.6-terra via OpenCode; added mocked-gh executable coverage and fixed checksum sidecar EOF validation]"
- Revert "fix(release): parse final checksum sidecar record"
- cover recovery asset reconciliation
- cover bounded selection artifact fallback
- assert process-local temp isolation [AI: OpenAI gpt-5.6-sol via OpenCode]
- Cache Rust inputs without weakening gate isolation
- centralize argument fixtures [AI: OpenAI gpt-5.6-terra via OpenCode]
- Resolve runner-owned runtime pins before local validation
- Make Cook continuation authoritative and exactly once
- use real paths for finalization fixtures
- assert controller-local placement stamp [AI: OpenAI gpt-5.6-sol via OpenCode]
- cover connected refresh blockers
- Preflight provider runtime readiness
- Derive Cook budgets from retry intent
- Support draft PR finalization in Cook
- Refresh build identity after linked-worktree commits
- Diagnose provider failures behind malformed evidence

### Fixed
- prioritize current main
- keep publication finalizer-owned
- fail closed asset reconciliation
- bind the advertised repair-plan stop to its reported lease
- integrate recovery validation
- integrate remaining handoff repairs
- integrate recovery and provenance repairs
- preserve process-local isolation boundaries
- restore exact shard isolation
- preserve candidate gate evidence
- close integration review gaps [AI: OpenAI gpt-5.6-sol via OpenCode]
- version Rust selection artifact contract
- materialize bounded Rust selection
- union changed Rust test identities
- reject Cargo gates selecting zero tests [AI: OpenAI gpt-5.6-sol via OpenCode]
- route review timeouts to continuation [AI: OpenAI gpt-5.6-sol via OpenCode]
- bound review-form continuations [AI: OpenAI gpt-5.6-sol via OpenCode]
- restore deterministic CLI contracts [AI: OpenAI gpt-5.6-sol via OpenCode]
- resolve registered primary paths [AI: OpenAI gpt-5.6-sol via OpenCode]
- prune moved promotion fingerprint [AI: OpenAI gpt-5.6-sol via OpenCode]
- register reverse Cook repository [AI: OpenAI gpt-5.6-sol via OpenCode]
- prune stale source fingerprints [AI: OpenAI gpt-5.6-sol via OpenCode]
- keep temp isolation process-local [AI: OpenAI gpt-5.6-sol via OpenCode]
- contain source process trees [AI: OpenAI gpt-5.6-sol via OpenCode]
- make controller contracts deterministic [AI: OpenAI gpt-5.6-sol via OpenCode]
- isolate shard runtime state [AI: OpenAI gpt-5.6-sol via OpenCode]
- preserve compact review candidates [AI: OpenAI gpt-5.6-sol via OpenCode]
- parse final checksum sidecar record
- fail closed recovery asset reconciliation [AI: OpenAI gpt-5.6-terra via OpenCode; hardened rebuilt draft asset digest reconciliation and validation]
- complete AdoptArgs fixture [AI: OpenAI gpt-5.6-sol via OpenCode]
- resolve adoption attempt run IDs
- prove inherited adoption failures
- recover manual finalization preflights
- infer explicit workspace repository
- clamp implicit provider rotations
- fail closed without nofollow inventory reads
- harden inventory measurement evidence
- accept validated inventory evidence
- reconcile stranded draft assets
- run recovery helper from control revision
- Fix terminal provider supervision cleanup
- Fix Cook gate-feedback declaration and recovery budgets
- Fix Lab capability handshake admission
- bound artifact inventory
- keep terminal Lab artifact reads local
- preserve Cook child retry lifecycle
- isolate fanout liveness attribution
- require durable local handoff ownership
- unify cook-batch batch identity
- verify Linux consumers resolve published release
- retire stale state-loss replays
- admit test shards within capacity budget
- prioritize current work over stale projections
- bound evidence output
- guide disconnected status recovery
- surface global health from unattached contexts
- skip ineligible queued work
- retain nested run evidence
- route artifact queries to runners
- align doctor exit with readiness
- reconcile disconnected generation state
- prove local cancellation reaps owned tree
- keep fixture name out of executor tests
- retain service startup evidence
- unbreak the observation store suite and main's test build
- validate package-only before dispatch
- prevalidate package-only readiness
- preflight recovery before mutation
- guard recovery and package-only readiness
- retain local package preflight requirement
- reject vacuous readiness evidence
- preserve validated readiness disposition
- certify portable readiness evidence
- wait for durable state instead of racing the daemon supervisor
- bind readiness to child provenance
- retain failed portable readiness outcomes
- continue blocked promotions directly
- repair 8 tests failing on main from one stale path assumption
- retire typed fresh state-loss refusals
- retain failed portable gate evidence
- retain blocked refresh promotions
- retire terminal legacy replacement replays
- retire rejected state-loss replacement
- budget invocation temp bases
- connect disconnected refreshes
- retain failed provider artifacts
- canonicalize scenario paths
- expose provider runtime evidence refs
- enforce liveness on monotonic deadline
- add deterministic development build
- keep hermetic invocation roots socket-safe
- admit unverified reverse runners
- align required gate shard contract
- resolve explicit relative path overrides
- isolate Cook release gate fixtures
- separate query and subject status
- make detached handoff cancellation durable
- route absolute finding paths through fixers
- prioritize actionable diagnosis evidence
- bind provider workspace permission root
- require complete platform asset set
- stop candidate work after PR closure
- route extension setup through daemon
- Fix runtime tool readiness command prefixes
- enforce --runner/--placement exclusivity regardless of position
- cap batch concurrency and add a wall-clock deadline
- config-drive admission timing and back off the queue poll
- propagate the notification route to child processes
- type the fanout portfolio wire format and surface truncation
- bound the staging observation loops and fix a poll livelock
- summarize selected review candidates
- retain nested failure artifacts
- persist canonical argv provenance
- finalize applied recoverable candidates
- report live descendant heartbeats
- Fix candidate daemon freshness verification
- scope baseline drift comparison

## [0.334.0] - 2026-08-07

### Added
- list recoverable jobs
- local differential test verdict with a sha-keyed baseline cache
- answer "is my fix released yet?" with contains and gap
- materialize script files [AI: OpenAI GPT-5.6 Sol via OpenCode general coding subagent - implemented runner script materialization, tests, and docs]
- add per-task gate profiles [AI: OpenAI GPT-5.6 Sol via OpenCode]
- add bounded global snapshot [AI: OpenAI GPT-5.6 Sol via OpenCode]
- read JSON pointers [AI: OpenAI GPT-5.6 Sol via OpenCode - used to inspect config pointer behavior, implement targeted reads, and run focused verification]
- discover notification transports [AI: OpenAI GPT-5.6 Sol via OpenCode: traced transport contracts and implemented tested discovery]

### Changed
- define the running-staleness threshold once
- ratchet the audit suppression baseline so it can only shrink
- remove the dead --wait global flag
- materialize the controller fixture on read, not per home
- skip the duplicated pre-test lint on every Test shard
- cover proxy-free session fixture

### Fixed
- converge when stop ownership disappears
- honor readiness cleanup budget
- bind preview host claims to the ingress host authority
- recover stale SSH diagnostics [AI: OpenAI GPT-5.6 Sol via OpenCode general coding subagent used to implement, test, and document this change]
- converge selected runners under controller lease (#11771) [AI: OpenAI GPT-5.6 Sol via OpenCode]
- complete session test fixtures [AI: OpenAI GPT-5.6 Sol via OpenCode]
- fall back to the newest installable release instead of 404ing
- enforce the argv separator rule with a source guard
- gate publication on the complete declared asset set
- preserve explicit AI disclosure [AI: OpenAI GPT-5.6 Sol via OpenCode]
- reconcile retained active counts [AI: OpenAI GPT-5.6 Sol via OpenCode]
- ignore root-generated artifacts [AI: OpenAI GPT-5.6 Sol via OpenCode]
- reject extension parity on an uncommitted controller checkout
- report every terminal run state as terminal in liveness
- unbreak main -- 9 RunnerSession literals missing proxy_forward
- add the missing proxy_forward initializers
- stop rebuilding the workspace on every cargo invocation
- restore warning-clean staging [AI: OpenAI GPT-5.6 Sol via OpenCode]
- avoid lazy notification result [AI: OpenAI GPT-5.6 Sol via OpenCode]
- restore warning-clean Clippy baseline
- report invalid installed manifests [AI: OpenAI GPT-5.6 Sol via OpenCode; used to implement and test manifest diagnostics]
- retain explicit exec durability
- forward controller proxy to SSH sessions
- stop reading forwarded remote arguments as Homeboy's own

## [0.333.0] - 2026-08-06

### Added
- expose managed service contract
- supervise provider sessions with a resource policy
- type the agent-task dispatch-handoff seam over Lab offload
- support bounded cleanup deadlines
- route daemon fallback to live staging [AI: OpenAI openai/gpt-5.6-terra via OpenCode wired production transport fallback and receipt persistence]
- add deferred controller projection [AI: OpenAI openai/gpt-5.6-terra via OpenCode implemented fallback receipt ledger and tests]
- admit packaged staging jobs
- bind staged source artifacts
- model composite phase placement
- route sealed staging to live runners
- persist sealed staging handoffs
- add sealed runner staging operation
- support explicit local apply
- define direct detached handoff contract

### Changed
- route runs findings/hotspots through the runs_service facade
- AI assistance: OpenCode with OpenAI gpt-5.6-sol implemented and verified this change with Chris Huber.
- prove staged workspace source use [AI: OpenAI gpt-5.6-terra via OpenCode strengthened the reverse staging E2E fixture]
- add authenticated staging fallback E2E [AI: OpenAI gpt-5.6-terra via OpenCode implemented production-route fixture and acceptance coverage]
- complete managed SSH session fixtures
- verify selector exclusivity
- cover cold sharded test builds [AI: OpenAI GPT-5.6 Sol via OpenCode]
- allow sharded tests to report complete counts [AI: OpenAI GPT-5.6 Sol via OpenCode]

### Fixed
- produce declared local artifact [AI: OpenAI GPT-5.6 Sol via OpenCode]
- retain command capture evidence [AI: OpenAI GPT-5.6 Sol via OpenCode]
- preserve valid scoped Lab conflicts [AI: OpenAI GPT-5.6 Sol via OpenCode]
- reap the remaining process group before joining capture readers
- align runtime tool readiness
- preserve provider inventory [AI: OpenAI GPT-5.6 Sol via OpenCode]
- route controller-owned reads locally [AI: OpenAI GPT-5.6 Sol via OpenCode]
- bound fixer lifecycle [AI: OpenAI GPT-5.6 Sol via OpenCode]
- honor explicit local wait [AI: OpenAI GPT-5.6 Sol via OpenCode]
- normalize successful failures summaries [AI: OpenAI GPT-5.6 Sol via OpenCode]
- unbreak main -- scope terminator returned Result<()> as Result<bool>
- report declared-but-unparsable actionable metadata instead of dropping it
- preserve compact fix summaries [AI: OpenAI GPT-5.6 Sol via OpenCode]
- fund the attempts the wrong-schema cook fixture declares
- expire stale notification claims
- claim lifecycle source observations
- persist notification delivery outcomes
- isolate daemon lifecycle namespaces
- install automatic retention by default
- cover command surface drift
- generate command index
- route lab typo hints to runners
- accept null workspace owner requests
- compose refresh readiness with owner counts [AI: OpenAI GPT-5.6 Sol via OpenCode]
- verify refresh admission readiness [AI: OpenAI GPT-5.6 Sol via OpenCode]
- admit past unresolved generation history [AI: OpenAI GPT-5.6 Sol via OpenCode]
- bind refresh generations to binary bytes [AI: OpenAI GPT-5.6 Sol via OpenCode]
- converge versioned runner source pins [AI: OpenAI GPT-5.6 Sol via OpenCode]
- reconcile status job count semantics [AI: OpenAI GPT-5.6 Sol via OpenCode]
- an empty gate set is not a pass
- resolve config from target checkout
- keep a controller-local run controller-owned for its whole lifecycle
- attribute cook activity to the provider, not homeboy
- retain reverse unverified admission [AI: OpenAI gpt-5.6-terra via OpenCode aligned typed reverse availability gate]
- scale test shards beyond timeout capacity
- execute staged source jobs
- scale test shards for the full inventory
- bound deferred projection reconciliation
- durably serialize fallback projections [AI: OpenAI gpt-5.6-terra via OpenCode added locked fsynced receipt ledger publication]
- package fallback source trees [AI: OpenAI gpt-5.6-terra via OpenCode replaced recipe staging with source packages and terminal runner reconciliation]
- report staged runner job IDs [AI: OpenAI gpt-5.6-terra via OpenCode aligned projection receipts with packaged runner jobs]
- carry staged source descriptors [AI: OpenAI gpt-5.6-terra via OpenCode adapted deferred projection receipts to the runner source artifact contract]
- reconcile deferred staging receipts [AI: OpenAI gpt-5.6-terra via OpenCode repaired startup projection and CLI contracts]
- recover staged queue admission
- scope artifact identity check to Unix
- serialize sealed staging admission
- record actual terminal signal
- correct generic Lab profile fixture
- do not supervise a plan that declares no services
- preserve unclassified controller placement [AI: OpenAI GPT-5.6 Sol via OpenCode]
- clarify malformed capacity ledger errors [AI: OpenAI GPT-5.6 Sol via OpenCode]
- remove control-plane orchestration footguns
- report actionable worktree candidates
- resolve self artifacts from binary identity
- migrate lock-only Cargo targets

## [0.332.0] - 2026-08-06

### Added
- add durable managed services

### Fixed
- gate executor root device/inode check to unix
- restore Rust 1.95 warning-clean gate

## [0.331.0] - 2026-08-05

### Added
- make untagged runner-download caches reapable via --include-untagged
- make leaked test homes visible and reapable

### Changed
- stop the helper fixture swallowing the failure it hit
- derive readiness from inventory [AI: OpenAI GPT-5.6 Sol via OpenCode]
- move three single-consumer modules out of homeboy-core (113 -> 110 pub mod)
- adopt PresentationArgs for the output-format --json

### Fixed
- rebase postprocess path aliases
- configure provider operation deadlines
- preserve bounded status diagnostics
- bound startup recovery ownership
- clear the runner-evidence provider between hermetic tests
- stop a test-only import blinding the verdict scan
- stop counting zombies as a live process group
- preserve durable readiness compatibility [AI: OpenAI GPT-5.6 Terra via OpenCode]
- share routed Lab admission builder [AI: OpenAI GPT-5.6 Sol via OpenCode]
- unify placement admission compilation [AI: OpenAI GPT-5.6 Sol via OpenCode]
- export full provider catalog [AI: OpenAI GPT-5.6 Sol via OpenCode]
- observe provider catalog in preflight [AI: OpenAI GPT-5.6 Sol via OpenCode]
- share provider admission plan [AI: OpenAI GPT-5.6 Sol via OpenCode]
- unbreak main — restore compilation and fix the gate artifact-root guard
- Fix bounded detached runner-exec recovery
- bound shared status projections
- skip duplicate recovery in internal startup
- report server health probe state
- stop the controller death guard from holding the child's stdin
- require explicit managed session lifetime
- bound managed session operations
- report unverifiable daemons as unverified, not healthy
- gate the fixture test-double backend behind test-support
- route production temp_dir scratch through the artifact root
- report live ruleset enforcement instead of implying it
- settle detached handoffs instead of leaking phantom running runs
- stop a dirty controller marking every Lab runner stale
- bound and share runner readiness probing
- validate declared sidecar payloads after a run
- make truncated run pages detectable and paginable
- make postprocess recovery transactional
- complete runtime tool capability evidence

## [0.330.0] - 2026-08-04

### Added
- make stale runtime-overlay escalation configurable per runner
- attach provider-neutral runtime tools
- attach managed services
- layer capability requirements
- surface stale reconciliation preview
- compose artifact postprocess steps
- serve local Cook detach by re-executing in a new session
- declarative command policy for cook
- carry provider activity on cook heartbeats and status
- report controller binary staleness
- discover compatible candidates
- report orphaned stack provenance
- bound output and report progress
- materialize portable runner stacks
- report status without checkout
- add placement readiness preflight
- preflight cook continuation

### Changed
- collapse the three version-target readers into one spine
- preflight selected runners
- shard Rust suite across four jobs
- Preserve inherited gate failure truth
- Authorize Cook-owned dirty continuation
- align two cook fixtures with the workspace and lineage contracts
- add durable Cook compatibility fixture
- delete source-policing tests and archaeology
- declare structured sidecars on the routed lint fixture

### Fixed
- bootstrap checks with candidate binary
- convert the deploy String error channel to structured errors
- bound active discovery
- persist inspectable lifecycle
- expose typed runtime recovery
- unify admission readiness
- converge stale runner generations
- converge doctor repair with Lab admission
- repair five contract regressions and their stale fixtures
- make --to-worktree auto-creation honest
- omit absent optional archive paths
- bind retry actions to durable owners
- clean managed source caches
- enforce artifact reserve before cook
- preserve shared Cargo target routing
- retain runtime temp storage under pressure
- drop unused PlacementReadinessRequest import in offload tests
- derive the execution budget from configured rotation
- clear workspace test-target warnings blocking every open PR
- complete Lab readiness fixture migration
- migrate cook progress fixtures
- constrain Lab preflight invocation
- enumerate available backends when no default is configured
- register audit compiler-warning provider at CLI startup
- contain and reap provider process trees
- make provider availability mean dispatchable
- Fix warning-clean and workspace compile regressions
- reject empty stdin scripts
- hydrate evidence diagnostics
- eliminate default build warning flood
- project truthful lifecycle status
- handle merge-headed stack PRs
- report current recovery actions
- reap remote descendants
- diagnose persisted session readiness drift
- share Lab admission planning
- stop exec'ing a temp script that is still open for writing
- refresh placement before refusal
- bound actionable show output
- recover timeout patch artifacts
- survive observer disconnects
- trace continuation admission decisions
- inspect exact Cook attempts
- reject only actual runtime identity drift
- predict full baseline drift in PR scope
- derive the candidate tree without Git's stat cache

## [0.329.1] - 2026-08-04

### Fixed
- authenticate legacy applied promotions
- resume partial-failure reviews

## [0.329.0] - 2026-08-04

### Added
- reconcile missing active manifests
- fence workspace reconciliation

### Fixed
- only report a budget as exhausted when one was reached
- authenticate dirty review continuation
- give the rotation baseline test a durable run record
- give the scratch-retry scheduler test a durable run record
- align recovery fixtures with runtime contracts
- resume timed-out review forms
- regenerate CLI reference contract

## [0.328.1] - 2026-08-03

### Fixed
- load config from exact ref
- complete tunnel identity session literals
- keep fatal ancestry phase truthful
- persist tunnel process identity
- classify refresh terminal failures
- make daemon mutation reservations crash-safe
- retain ancestry refresh evidence
- harden generation recovery ownership
- fence orphan adoption
- dedupe generation tunnel recovery
- retain non-agent jobs on disconnect
- isolate durable job recovery
- expose refresh failure actions
- reserve daemon mutations
- preserve legacy status recovery actions
- fence recovery generation mutations
- retain accepted job ownership on disconnect
- coordinate retained job tunnels
- retain required refresh evidence
- fence reconnect generation admission
- recover polling through job owner
- preserve status action runner ids
- summarize refresh substeps
- retain uncertain workspaces for reconciliation

## [0.328.0] - 2026-08-03

### Added
- give findings a structured line number
- declare package artifact readiness
- finish intentional no-change outcomes

### Changed
- Bound daemon startup cleanup
- hydrate real dependency roots only
- Declare Cook terminality instead of inferring it from an open status vocabulary
- Bound controller-local agent-task readers
- Bound gate-toolchain preflight execution
- Project authoritative terminal Cook status

### Fixed
- reclaim leaked tempdirs by owner liveness, not age
- acknowledge cancellation promptly
- converge runner recovery with controller
- bound unchanged heartbeat output
- repair two semantic merge conflicts breaking main
- restore compilation after the package-artifact gate field
- compile package artifact test fixtures
- see inline test modules and unrestored env mutations
- stop a gate test from deleting HOME for the whole process
- make manual identity usable
- bundle complete partial clone snapshots
- grant gate-fix candidate reads
- continue from latest failed attempt
- match source-policy terms against lexical projections
- only a complete audit run may close issues on absence
- keep status observationally read-only
- classify inherited gate failures
- make agent-task history bounded
- bind verification claims to gate evidence
- stop rendering finding fingerprints as bullet labels
- accept replacement gate proof
- resolve substantive candidates in readers
- preserve derived Lab destination
- recover unreachable idle daemon leases
- bound terminal inspection reads
- preflight effective retry budget
- retain base-bound patch after provider failure
- keep the gate temp root short and non-symlink

## [0.327.8] - 2026-08-03

### Changed
- relocate nine single-consumer modules out of homeboy-core (123 -> 114 top-level modules)
- extract homeboy-deploy (and the homeboy-version crate it required)

### Fixed
- restore direct HOME resolution for the runtime root
- attach successful retries to durable lineage
- restore Rust test parallelism now the home-root race is fixed

## [0.327.7] - 2026-08-03

### Fixed
- keep gate retries in current workspace
- preserve singleton lock identity
- resolve the home root through a lock, not a racing getenv
- resolve isolated temp aliases
- finalize from latest promotion evidence
- avoid recursive live lease recovery guidance\n\nAI assistance: OpenAI gpt-5.6-sol via OpenCode implemented and verified the recovery diagnostic repair. Chris Huber remains responsible for every line.

## [0.327.6] - 2026-08-02

### Fixed
- make structured-sidecar and manifest declarations load-bearing
- artifact hygiene — enforce the FK invariant, cap inlined artifacts, widen unattended retention, bound rig logs
- gate hot local fallback
- derive issue-owned worktrees

## [0.327.5] - 2026-08-02

### Fixed
- run the Rust gate single-threaded so env writers cannot race readers

## [0.327.4] - 2026-08-02

### Changed
- consolidate contract crates 16 -> 13 and collapse duplicate artifact-pointer shapes

### Fixed
- make policy denials terminal
- bound the scheduler suite's spin-waits so a stall names a test
- bound hermetic subprocess waits so a hang names a test
- consolidate the changed-scope, mutation, and presentation vocabularies
- collapse five duplicated primitives (shell quoting, duration parsing, fs locks, SSH transient list, triage watch exit code)
- skip the guaranteed draft 404 (#11145); make the Lab help-visibility table testable
- stop unbounded_output_capture and core_boundary_leak from failing open
- verify selected binary activation

## [0.327.3] - 2026-08-01

### Fixed
- retire the core-boundary policy's self-inflicted noise, see interpreters, derive the policy section
- use GitHub App client IDs
- document the two-layer defaults contract, fail safe on a malformed override

## [0.327.2] - 2026-08-01

### Fixed
- execute the computed repair plan, and dispatch daemon recovery
- modernize workflow actions
- complete reverse broker receipt fixture
- add io/json From impls and a cause chain, and stop discarding the errno at five deploy sites
- carry gh command evidence through release publication verification
- wire the disk budget to a decision, and keep cleanup runnable at zero inodes
- put runtime temp on the data volume and probe the config volume in retained-storage
- consolidate multi-extension ownership onto resolve_owner, add --capability-extension

## [0.327.1] - 2026-08-01

### Changed
- cover supervised output shutdown
- verify durable artifact retrieval

### Fixed
- share immutable controller runtime pins
- finalize delayed artifact results
- lint the materialized rig spec, and add duplicate-key, env-agreement, and workload-import checks
- retain daemon recovery authorization
- preserve recovery eligibility
- guard dead lease recovery candidates
- bound safe ordinary shutdown
- bound supervisor output retention
- hide expired artifact sources after promotion
- retain required artifacts durably
- keep CLI help independent of controller state
- keep the default cook report actionable by forwarding failure_context
- rehydrate a cook's notification route across processes
- resolve a Cook id in the agent-task activity probe
- stop reporting a prior session's run id from two cook paths
- confirm terminal status before reporting a run completed
- verify intentional no-change results
- clean captured attempt worktrees
- reject escaping tracked symlinks

## [0.327.0] - 2026-08-01

### Added
- activate the layer_ownership architecture gate

### Changed
- fail the build when a provider registry is never wired

### Fixed
- Fix adoption remediation observability
- run workspace shell programs under a pipefail-capable interpreter
- stop discarding declared harvest_excludes on config load
- make the response envelope one contract, not two
- Fix durable cleanup submission response
- gate declared test secrets before dependency hydration
- decode controller job responses

## [0.326.1] - 2026-07-31

### Changed
- Test aggregate cleanup lifecycle

### Fixed
- hydrate pathless Lab candidates
- bound PR test execution scope
- Fix aggregate cleanup control plane
- default runner list to a compact actionable view
- preserve bench workspace identity for retry

## [0.326.0] - 2026-07-31

### Added
- reconcile portfolio lifecycle
- require durable acceptance verdicts
- persist canonical placement decisions
- authenticate provider execution context
- model candidate dependencies

### Changed
- materialize dry-run worktrees
- model pending acceptance state
- isolate durable finalization evidence

### Fixed
- stop argument provenance panicking on unresolvable ids
- make Test phases restartable
- retain active portfolio findings
- activate bounded portfolio recovery
- preserve recipe corrections after rebase
- persist safe child recovery
- preserve direct exec lifecycle evidence
- fail closed on legacy context evidence
- separate placement outcome domains
- require consumed execution receipts
- recover manual finalization intent
- retain gate baseline artifacts
- resolve Cook aliases to selected attempts
- reject incomplete mixed checks
- protect a target directory that a build currently owns
- route project checks through providers
- stop spawning extension ready_checks on the runtime path
- rearm dependent verification
- derive the store schema version from its migration list
- own staging workspace lifecycle

## [0.325.0] - 2026-07-30

### Added
- preserve argument source provenance

### Changed
- drop the CLI reference docs gates
- construct component attachments with ..Default::default()

### Fixed
- preserve test budget ordering
- resync the CLI reference contract with the checked-in pages
- report inode pressure alongside byte capacity
- resolve a draft by id instead of scanning every release
- canonicalize provider policy digest
- emit valid lint remediation commands

## [0.324.0] - 2026-07-30

### Added
- layer provider target inputs
- retain idle worktree artifacts
- project conditional secret identities

### Changed
- repair four assertions stale since member tests stopped running
- isolate CLI reference contract
- isolate cook handoff fixtures from controller transport
- pin the control-binary lineage that makes recovery work

### Fixed
- compact direct lint summaries
- report unverified manifest evidence
- preserve provider component path
- keep inspection commands out of startup recovery
- fail local lint writes without changes
- validate cook arguments before routing bail-outs
- bound startup evidence recovery
- restore compilation after the deployment provider input field
- attribute attach-path lock timeouts
- bound piped command deadlines
- resolve component versions deterministically
- preflight reconstructable exact-ref artifacts
- refuse to publish a partially uploaded draft
- rebase monorepo component paths atomically
- resolve linked worktrees before fast fallback
- persist exact-ref lifecycle progress
- retain preparation build provenance
- complete multi-ref preflight diagnostics
- validate head branch in dry runs
- return an incomplete published release to draft
- skip recovery for inventory readers
- bound aggregate output
- converge controller skew recovery
- isolate category failures
- continue after temp removal failures
- reconcile artifact outcome counts
- converge compatible refresh promotions
- allow persisted notes during planning

## [0.323.2] - 2026-07-30

### Fixed
- allow persisted notes during head recovery
- keep recovery artifact paths relative
- rebind authoritative idle lease
- target configured runner identity

## [0.323.1] - 2026-07-30

### Changed
- optimize hash crates in dev builds, cutting cook tests 26x

### Fixed
- align Homeboy Cargo artifact path
- rebind durable replacement replay
- make promotion capabilities cross-platform
- cook homeboy
- project outputs into null inputs
- report supervised timeouts instead of a bogus SIGKILL failure
- attribute generation daemon stores
- restore Lab submission boundary
- exclude recovery journals from peer scans
- bind review follow-up model lineage

## [0.323.0] - 2026-07-29

### Added
- own direct runner temp workloads
- batch component path attachment
- converge paginated workspace pruning
- scope invocation temp to managed owners
- run provider dry-run commands
- lower extension deployment providers

### Changed
- make deploy guard baselines independent of host state
- cover mixed convergence resume
- extract cleanup command contract
- require complete main gate set
- Extend the measurement registry to the shell/YAML gate layer

### Fixed
- preserve malformed record fixtures
- inject promotion provider timeouts
- authenticate tracked continuation state
- Fix initial Cook review-form projection
- shorten invocation temp socket paths
- carry verified branch identity to prepare
- harden local runner recovery
- recheck after controller upgrade
- resolve remote default branch + honor cook's @file prompt contract
- detect managed roots before payload binding
- retain invocation result artifacts
- stop trailing comments from hiding every later symbol
- cover managed invocation temp lease protection
- surface controller compatibility skew
- protect active Cargo targets
- converge runner binary identities
- make runtime temp retention portable
- block dead-lease replacement conflicts
- revalidate supervised stale stops
- repair reclaimable root fixture
- preflight head recovery identity
- quick-win batch wave 2 from the 2026-07-29 issue triage (5 issues)
- make the config lock reentrancy-safe and bounded
- require recovered artifact provenance
- restore workspace test compilation after the deployment provider field
- contain mutation child trees
- adopt canonical recovery assets
- expose runtime promotion admission waits
- converge failed package outputs
- resolve head tags by commit identity
- quick-win batch from the 2026-07-29 issue triage (8 issues)
- scope runtime temp age override to managed entries
- guarantee zero-finding lint evidence

## [0.322.1] - 2026-07-29

### Added
- converge owned stores automatically

### Changed
- memoize executable digests per observed file identity
- drop the reverse Cook queue acceptance test
- make the reverse cook acceptance failure self-describing

### Fixed
- Fix retained storage filesystem reconciliation
- expose result writer to extension runners
- persist terminal authority outside config lock
- preserve published bytes during recovery
- complete published recovery assets
- materialize fresh lifecycle before promotion lookup
- propagate declared test secrets to local children
- fail fast on unleased daemon conflicts
- skip a superseded push instead of failing it

## [0.322.0] - 2026-07-29

### Added
- a shared measurement_ok invariant, so a gate cannot report success without proving it measured
- make a slow test a first-class finding
- produce the evidence manifest instead of only reading it
- widen core-agnostic-source term coverage
- prune managed binary caches
- give notifications a structured payload and make cooks emit
- drop confirmation flags the lifecycle controller already proves
- add shared ScopeArgs clap group for entity selection

### Changed
- isolate cook handoff CLI subprocesses
- Add automatic bounded Cargo retention
- Preserve failed Cook continuation claims
- restore continuous rolling releases
- Resume exact tracked promotion candidates
- pin that shell gate commands infer no toolchain
- Finish terminal Cook candidates across runtime generations
- Configure worktree provider lookup bounds
- Recover detached Lab Cook candidates
- one watch loop, and pin the ScopeArgs boundary
- collapse structurally identical artifact-ref types
- fold scaffolding-only crates and collapse duplicate enums
- convert the last provider singleton to provider_registry_arc!
- Collapse five structurally identical artifact-ref types, and disambiguate the three named ArtifactRef
- Generate the CLI reference from clap
- delete GlobalArgs and the dead ops descriptor spec column
- handle removed hermetic environment values
- hoist retention store and reap artifact-root scratch
- split platform mode read into cfg-gated helpers
- flatten ScopeArgs into status
- flatten ScopeArgs into build
- flatten ScopeArgs into triage landing
- trim artifacts facade to symbols with real consumers
- delete dead extension-manifest surface

### Fixed
- prefer stale materialized workspace cleanup
- keep gate feedback out of mutation startup
- stop the release check laundering a detached HEAD into "nothing to release"
- converge adoption gate cancellation
- complete adoption cancellation after process kill
- preserve declared base through promotion recovery
- normalize daemon health envelopes
- hand off successful Main Guard proof
- verify failed release rollback head
- reconcile draining generations over SSH
- align agent tests with durable contracts
- project a terminal reverse result after the worker exits
- make release lint baseline-aware
- bind qualification repository context
- block landing until exact-head checks settle
- discover retained Cook artifacts by task id
- bound runner disconnect recovery
- model pending reverse runner results
- qualify immutable Main Guard candidates
- queue all runner execs at capacity
- route nested singular test directories
- keep explicit local cook continuation on controller
- retain workspace authority through cleanup
- report an exhausted test budget as a timeout, not a harness failure
- preserve finalized artifact media types
- keep deferred workload reads side-effect free
- bound recovery control-binary lineage to the release target
- stop collapsing signal kills into provider_empty_stdout and stop redacting log prose
- finalize and unregister ephemeral attempt Git worktrees
- accept runner-bound Cook retry plans
- propagate force through Cook retry reservation
- bound atomic artifact publication names
- separate evidence-contract failures from workload failures and make fuzz proof reviewer-ready
- route review tests through Lab
- three CLI-surface bugs — refresh-plan --output collision, git error leak, extension readiness gating
- prune terminal lifecycle workspaces
- preserve mixed-runtime Cook continuation
- adopt a complete draft without rebuilding, and name inventory mismatches
- separate worktree ensure timeout
- expect cargo-dist's full published asset inventory
- make the audit-corpus and release-workflow gates assert effects
- contain and tag runner artifact downloads
- recover Lab Cook continuation runtime pins
- make runner reconnect recovery deterministic
- give runner-downloads an ownership, age, and liveness predicate
- unify canonical candidate status
- publish intentional assetless drafts
- recover substantive Cook candidates
- retain nested test evidence
- compare deployed package contents
- make agent task retries idempotent
- poll reverse staging through broker
- read nested review corpus summary
- align finalizer runtime baseline
- preserve GitHub failure diagnostics
- allow unmatched convention exceptions
- make the post-merge audit gate actually scan, and unblind the source-policy corpus
- preserve reverse broker handoff transport
- close the two formatter blind spots that hid 34 files from cargo fmt
- resolve every cleanup entry point through one retention policy
- adopt verified stranded drafts
- strip AppleDouble extension metadata
- one currency verdict for materialization staleness, and two fail-open bugs it exposed
- wire WorkloadSpec.lifecycle and report the lifecycle_snapshots drift class
- include crates/contracts/* in the workspace
- preserve runner failure evidence
- reconcile jobs across transports
- align Windows release contract
- keep raw agent tool dispatch local
- never report a tag as delivered over an unpublished draft
- unify deploy and harvest tree walks behind one scanner
- migrate legacy shared cargo targets
- initialize staging adapter once
- configure controller reviewer origin
- admit generic detached command recipes
- require exact reviewer routes
- durably hand off detached bench runs
- return controller artifact references
- expose extension test result sidecar
- populate daemon repair_plan across the SSH boundary
- retain controller runtime for cook continuation

## [0.321.1] - 2026-07-27

### Changed
- persist terminal evidence
- cover bounded inspection
- gate main on the full release-blocking suite after every merge

### Fixed
- make migration 12 idempotent
- keep workspace prune below ARG_MAX
- persist evidence before returning references
- recover boundary migration crashes
- bootstrap stable generation boundary
- preserve stable generation boundary
- atomically refresh dependency generations
- reap stale materialized workspace leases
- clarify Lab submission observation
- preserve rebased inspection contracts
- keep prune size accounting advisory
- bound no-id full status
- fail closed on unqueried jobs
- preserve bounded inspection state
- bound controller inspection
- resolve draft releases by id so recovery can finish them
- classify provider missing destinations
- recover stranded release tags without depending on HEAD
- derive agent-task diagnose next actions from the diagnosis
- collapse the agent-task activity report to one durable-record pass
- resolve agent-task activity ids through an indexed probe

## [0.321.0] - 2026-07-27

### Added
- add capability handshake contract
- project typed repair actions

### Changed
- drop the Windows release target and its pre-tag build gate
- retain Cook retry ownership
- format capability handshake
- Suppress lsof mount warnings during workspace prune
- Reconcile terminal Lab workspace lifecycle leases
- preserve hashless rig source fixture

### Fixed
- preserve cloned extension shared assets
- select changed sources that carry their own inline tests
- persist staging phase latency
- preserve newer recovery runtime
- validate prepared source outputs
- clarify explicit runner resource guidance
- compact nested command output
- recognize monorepo member sources in changed-scope drift
- leave a resumable command when a cook seal loses admission
- make cook placement guidance and runtime behavior agree
- name admission owners and queue uncoordinated callers
- make Lab admission reservations self-reconciling and nameable
- always emit the durable run id on detached handoff
- announce Cook run identity to non-TTY callers
- publish Cook identity before materialization
- record linked rig content provenance
- keep stale status reads bounded
- preserve Lab recovery on hot controllers
- preflight package installs
- propagate caller cancellation into bounded remote probes
- bound read-only remote probes and label partial results
- answer controller-local status without the runner

## [0.320.0] - 2026-07-27

### Added
- emit a reapable resource record per live lifecycle snapshot
- persist lifecycle snapshot handles in RigState
- execute lifecycle phases and capture snapshot handles
- add PipelineStep::Lifecycle variant
- add canonical sha256 content-hash primitive
- repair shared paths and services, not just symlinks
- make toolchain path discovery declarative

### Changed
- route sha256 hashing through the shared primitive
- guard declared safety paths against the clap command surface
- migrate worktree, tunnel, and stack safety and delete the imperative registry
- migrate runner command safety into the spec table
- migrate git and refactor command safety into spec tables
- migrate fuzz, rig, and db command safety into spec tables
- migrate agent-task command safety into the spec table
- migrate runs command safety into the spec table
- migrate extension, runtime, and cleanup safety into spec tables
- migrate self command safety into the spec table
- convert provider registries to provider_registry!
- convert homeboy-core provider registries to provider_registry!
- add provider_registry macros and convert homeboy-code-audit
- delete duplicate nested re-export groups
- build per-project deploy config with struct update syntax
- drop hardcoded DriftOptions language constructors
- remove unused extension-manifest accessors
- remove never-constructed RawOnly output-contract variants
- remove unreachable lab-runner connect recovery wrappers
- remove dead CommandExecutionPlan struct and methods
- format release GitHub client
- stabilize artifact index migration coverage
- format escaped cleanup regression
- cover bounded escaped tree cleanup
- delete the orphaned review-dossier directory
- format bounded asset cleanup
- index artifact queries
- assert cook continuation workspace identity
- cover pinned cook continuation runtime
- delete the dead deterministic-loop framework
- align artifact fixtures with safety

### Fixed
- keep unscoped provider discovery controller-local and bounded
- keep snapshot materialization POSIX-sh portable
- stop the prepared-source cache from breaking dependency-free offloads
- bound workspace prune page wall time
- import STILL_ACTIVE from its windows-sys 0.61 location
- keep scratch-scoped snapshot commands valid POSIX sh
- validate baseline fingerprint paths by existence, not file-ness
- route stop signals through portable process primitives
- declare review subcommand safety against real clap paths
- repoint runner_evidence tests at the generated slot accessor
- carry build exit code in structured error details
- show extension-provided commands in root help
- parse versions with semver instead of splitting on dots
- key the dependency cache on resolved tools, not PATH
- preserve bounded download supervision
- validate all persisted audit paths
- expose deprecated cleanup flag
- reserve directory rollback targets
- preserve explicit fanout workspaces
- avoid direct-child cleanup false positive
- validate baseline paths and crate scope
- bind fanout worktree paths
- require apply for cleanup
- gate dispatch on workload-declared capabilities
- reject non-public reviewer URLs
- bind fanout cook workspaces
- continue bounded workspace pruning
- roll back failed directory inserts
- own bounded asset cleanup
- preserve cherry-pick conflict state for resolution
- bound digestless asset reader cleanup
- honor configured retention in controller-runtime prune
- make multi-extension artifact resolution deterministic
- preserve bounded scratch cleanup semantics
- preserve terminal watch refresh
- accept full Windows PID range
- normalize changed component paths
- ignore fresh clone as downgrade authority
- bound digestless asset downloads
- restore pinned cook continuation workspace
- bound controller scratch detail output
- stop batch fanout from silently running every cook locally
- propagate notification routes onto fanout worker threads
- scope watch evidence refresh
- route nested extension JS smoke files
- support Windows operation claim liveness
- verify digestless GitHub assets by download
- preflight managed checkout safety
- converge stale macOS lease stops
- compare canonical package content
- reserve snapshot filesystem capacity
- make unattended harvest safe and diagnosable
- preserve pinned cook continuation
- honor explicit Cook model selection
- retrieve nested public artifacts
- bound Cook recovery readers
- preflight package asset ownership

## [0.319.3] - 2026-07-26

### Fixed
- hydrate destination gate workspace
- prevent printable secret env persistence
- resolve cook targets before creation intent
- recover Cook promotion failures
- recover direct SSH tunnel readers
- read asset digests from REST

## [0.319.2] - 2026-07-26

### Fixed
- run gate preflight in the invocation temp dir
- preserve promotion hydration policy
- atomically revalidate ssh workspace prune
- harden workspace prune probes
- harden terminal scratch recovery
- validate scoped Cook continuation
- bound promotion dependency setup
- gracefully clean interrupted children
- gate recovery publication on asset authority
- persist interrupted child evidence
- fail closed workspace prune liveness
- establish authoritative publication assets
- scope adopted candidates to parent base
- Fix scoped Cook continuation recovery
- recover stale terminal scratch
- hydrate nested promotion dependencies

## [0.319.1] - 2026-07-26

### Changed
- format runtime helper contract import
- bound compacted tombstone storage
- cover reused provider pid

### Fixed
- preserve promotion provider stdin
- complete gate preflight fixtures
- index replay tombstones
- preserve joinable local executions
- recheck moving-base destination
- bound compacted replay memory
- preflight declared gate commands
- preserve moving-base candidate lineage
- bound prepared source cache retention
- preserve daemon admission failure context
- preserve declared helper isolation
- preflight isolated gate toolchains
- provision declared runtime helpers
- reconcile local provider ownership
- reuse immutable prepared source views
- recover daemon startup token admission
- isolate moving-base candidate promotion
- complete bounded output follow-up

## [0.319.0] - 2026-07-26

### Added
- run an ordered sequence of steps

### Changed
- Recover committed adoption candidate baselines

### Fixed
- register harvest in the command spec registry
- preserve runtime handoff compatibility
- resolve #[path] mounts when scoping changed Rust tests

## [0.318.0] - 2026-07-26

### Added
- run external programs, not just homeboy commands
- consume extension-owned artifact declarations in canonical cleanup

### Changed
- Preserve continuation across runtime mismatch

### Fixed
- Fix explicit Cook continuation recovery
- recover cancelled scratch source state
- Fix stranded Cook retry recovery
- never remove artifact paths that Git tracks
- Fix adopted Cook finalization lineage

## [0.317.0] - 2026-07-26

### Added
- fire due schedules without an external timer

### Changed
- assert nested command identity in output errors
- exercise git workspace ownership

### Fixed
- preserve resource capacity fallbacks
- version skipped gate evidence
- fence dead generation tombstones
- fail fast ordered verification gates
- scale resource severity by capacity
- gate durable runtime set admission
- converge dead generation inventories
- Fix bounded output for agent readers
- Fix bounded Lab workspace pruning
- emit context-valid repo cleanup action
- attest normal Git directories
- preserve bounded run inspection
- make review lifecycle terminalization durable
- retain recipe-only failure identity
- retain durable failure identity
- emit review run id before stages
- bound persisted run reads
- preserve nested command identity in failures
- isolate job-owned workspaces

## [0.316.0] - 2026-07-26

### Added
- declare homeboy commands that run on a cadence

### Changed
- isolate release package plan fixture
- use generic unsupported command
- bind adoption proof to disclosure fixture
- defer unproven adoption fixture
- confine offload request fixtures
- authenticate Cook disclosure lineage

### Fixed
- attest Lab runner source snapshots
- clean release-owned package artifacts
- ingest declared gate diagnostic sidecars
- bind disclosure retention to provenance
- project declared outputs
- validate form-only gate lineage
- validate declared outputs
- consume producer gate diagnostics
- define required output contract
- resolve bounded gate diagnostics
- require structured provider outputs
- distill gate failure diagnostics
- preserve AI lineage disclosure

## [0.315.0] - 2026-07-26

### Added
- add component harvest

### Changed
- extract durable promotion job service
- confine offload request fixtures
- cover bounded cache tool probes
- close candidate policy contracts
- prove retained workspace ttl reaping
- unsafe candidate concurrency
- cover compact and full status
- initialize extension env requests
- cover deploy recovery checkpoint
- cover log follow transport recovery
- cover linked worktree metadata swaps
- format no-test policy

### Fixed
- point failed gates at a command that runs them
- deploy the tag the release actually created
- preserve green no-finalize results
- make controller recovery idempotent
- extract controller job service
- harden workspace attestations
- scope promotion lock isolation
- reject ambiguous runner artifact identities
- retain artifacts before workspace reap
- isolate promotion lock gate state
- attest isolated provider workspaces
- default offload test requests
- share effective remote path resolution
- retain selected candidate on resume
- scope cache restore rollback
- expose candidate completion policy
- persist cache lifecycle evidence
- keep uncertain handoffs fail-closed
- make runner terminal recovery idempotent
- preserve deferred candidate recovery
- select isolated candidate attempts
- persist terminal workspace evidence
- recover evicted runner terminal evidence
- complete dependency cache lifecycle
- wire nested crate harnesses
- preserve materialized rig component paths
- retain planner runner for dry runs
- prefer runner cancellation authority
- harden materialization cache restores
- scan crate test harness wiring
- select concurrent candidates
- retain failure workspaces through ttl
- reconcile accepted runner terminal races
- cache dependency materialization outputs
- make planned Lab commands executable
- bind fuzz paths to component checkout
- classify Cook continuation workload
- project new fleet drift states
- redact extension env secrets
- inject extension env on selected runner
- bind disconnect to authoritative daemon
- keep canonical status read-only
- validate cook sources before runtime pinning
- harden content drift manifests
- reconcile missing aggregate resumes
- report remote discovery truthfully
- upload durable assets under canonical names
- preflight cook prompt sources
- verify daemon endpoint before disconnect
- keep rig list local
- resume terminal attempts without aggregates
- canonicalize patch candidate status
- detect remote content drift
- dedupe canonical GitHub assets
- align metadata read routing docs
- claim managed cook continuations
- retain artifact run identity in inspect
- tighten provider discovery bounds
- persist adopted gate reconciliation
- make provider migration example runnable
- retain promoted dirty safety refusal
- capture resolved provenance
- finalize adopted baseline gate evidence
- diagnose legacy cook provider flags
- add managed cook continuation command
- exempt bounded metadata reads from resource policy
- preserve execution placement provenance
- bound provider and runner discovery output
- summarize failed run root causes
- preserve dirty provider diagnostics
- initialize prepared projection
- resume failed deploy targets
- prevent provider output deadlocks
- project terminal foreground progress
- route reconciliation to owning runner
- accept token-scoped daemon lease
- recover initial log snapshot
- revalidate finalization identity on resume
- preserve deploy recovery intent
- preserve changed-since reference semantics
- run changed-scope detector once
- scope stale reconciliation
- report foreground lifecycle progress
- resume job log follow after tunnel loss
- bind finalization publication identity
- bound provider liveness
- retry tokenless daemon startup
- preserve deploy source projection
- preserve escaped declaration replay keys
- attest linked git metadata
- resume directory artifact promotion
- finalize synchronous exec evidence
- attest follow-up baseline transitions
- make artifact promotion replay-safe
- attest baseline workspace transitions
- checkpoint evidence before retirement
- attest provider workspace identity
- bind no-test evidence to invocation
- recover terminal exec evidence
- bind payloads to effective run id
- bind workspace identity before spawn
- make lock-bypassing probes read-only
- validate no-test evidence markers
- scope bounded payload artifacts
- fence nested promotion leases
- support direct task worktree paths
- validate terminal exec bindings
- fail closed on missing execution evidence
- recover interrupted promotion leases
- keep diagnostics responsive during runtime promotion
- bound persisted evidence payloads
- reject primary workspace dispatch
- project terminal exec runs
- fail dependency preflight on installer errors
- resolve managed worktrees to their registered component
- resolve managed task worktrees like git status
- repair initial attempt alias after restart
- publish output after lifecycle materialization
- delay output run identity until durable
- harden output lease ownership
- claim output files before dispatch

## [0.314.2] - 2026-07-25

### Changed
- relocate loop-spec/controller validation to its module
- cover strict validation dependency flag activation
- enforce core-agnostic-source in core-side orchestration crates
- cover child process group reaping

### Fixed
- fail the lint gate on stale validation dependencies
- include active batch summary counts
- isolate private plan snapshots
- retain active batch children
- accept closed empty windows pipes
- snapshot private Cook plan files
- preserve batch terminal states
- pin runtime through runner admission
- support piped stdin on windows
- unify batch aggregate state
- secure detached Cook plan transfer
- cancel idle stdin pumps
- wait for stalled child reap
- rebuild preflight after runtime convergence
- retain detached Cook plan files
- report failed batch outcomes
- bound heartbeat-only runner stalls
- forward piped stdin
- converge runtime before Cook preflight

## [0.314.1] - 2026-07-24

### Changed
- cover no-op adoption when base equals candidate
- cover no-code-change disclosure guard

### Fixed
- bind promotion artifacts to verified bytes
- share Lab plan compilation
- adopt pre-existing immutable candidate after no-op review
- reject 'no code changed' disclosure when candidate changed files
- keep goals out of explicit task cells
- resolve gate baselines through controller artifacts

## [0.314.0] - 2026-07-24

### Added
- persist worktree provision evidence
- surface low-confidence bump on non-conventional histories
- add safe audit-baseline prune command

### Changed
- drive the dependencies dirty guard from declarations
- cover progress indicator activation and no-op safety
- prove provider provisioning boundaries
- cover git switch/checkout guard for explicit source path
- format fingerprint regression
- cover low-confidence bump warning
- Bound fresh cook review form retries
- hermetic extension parity materialization
- cover baseline prune; correct comma-churn framing

### Fixed
- excuse composer's regenerated metadata in dependency preflight
- stage bootstrapped changelog so first release does not block itself
- resolve deploy tags against pristine HEAD and isolate shared roots
- allow bootstrapped changelog in a new untracked directory
- bound git fetch and show progress so status can't hang silently
- advertise review test, not the nonexistent top-level test command
- don't switch/checkout an explicitly selected source checkout
- bind gates to checkpointed candidate
- preserve grammar quote delimiters
- recover supersession intents
- constrain follow-up path remapping
- make provider provisioning atomic
- accept command-result envelope in gate-feedback inputs
- describe adoption attempt policies
- route glob diagnostics to fixers
- fail closed on unmapped follow-up paths
- provision missing provider destinations
- allow pre-provider recipe corrections
- verify immutable candidate checkout
- route autofix through extension steps
- select Cook adoption attempts explicitly

## [0.313.0] - 2026-07-24

### Added
- add --raw for pipeable remote stdout

### Changed
- add rustfmt --all --check gate and clean the last drifted file

## [0.312.2] - 2026-07-24

### Changed
- cover core-boundary-leak comment skipping
- split runner-exec tests out of submit_and_persist
- extract log projection from lifecycle_ops
- extract lab-offload recording from lifecycle_ops
- extract runner-exec identity from lifecycle_ops
- extract cook-workspace restore from lifecycle_ops

### Fixed
- skip comment lines in core-boundary-leak ecosystem scan
- hydrate runtime overlay dependencies
- clear ambient Lab transport metadata
- preserve generic exec run ownership
- honor snapshot exclusions during harvest
- queue compatible promotion contenders
- hydrate runner evidence on controller
- reject local detach handoff
- preflight agent provider readiness

## [0.312.1] - 2026-07-24

### Fixed
- strip conventional prefix with hyphenated/punctuated scopes

## [0.312.0] - 2026-07-24

### Added
- feat(agent-task): surface local cook provider execution in logs
- feat(agent-task): wire cook finalization through the operation claim
- feat(agent-task): wire cook retry dispatch through the operation claim
- feat(agent-task): wire cook promotion through the operation claim

### Changed
- test(agent-task): cover local cook logs surfacing running provider execution
- test(agent-task): acceptance — concurrent passes admit one retry dispatcher
- test(agent-task): acceptance — duplicate passes produce one side effect each
- test(agent-task): cover finalization operation-claim exactly-once wiring
- test(agent-task): cover retry-dispatch operation-claim exactly-once contract
- test(agent-task): cover promotion operation-claim exactly-once wiring

### Fixed
- read top-level validation_dependencies from the manifest
- apply list query filters to remote runner listing
- skip un-inspectable worktrees instead of aborting the batch
- deploy the component-scoped release tag, not an unscoped one
- fall back to --no-hardlinks for cross-filesystem exact-ref clone

## [0.311.0] - 2026-07-24

### Added
- feat(agent-task): add durable exactly-once cook operation claims
- feat(agent-task): surface in-flight provider execution for local cooks

### Changed
- test(agent-task): drive moving-base cook test through the side-effect boundary
- refactor(agent-task): route cook side effects through one boundary
- test(agent-task): cover backend-scoped providers output
- cover summary-mode passthrough gating

### Fixed
- fix(agent-task): label JSON-spec flags correctly and hint @FILE on bare paths
- Fix rig path override checkout root fallback
- fix(agent-task): scope providers output to the requested backend
- capture child output in summary mode instead of streaming
- report skipped runner convergence instead of false success

## [0.310.5] - 2026-07-24

### Changed
- Reject unsupported rig component-field interpolation

### Fixed
- make changed-file mismatch error self-diagnosing
- fix(agent-task): replay retained runner events
- fix(agent-task): replay evidence across runtime pins

## [0.310.4] - 2026-07-24

### Changed
- Revert "fix(daemon): diagnose replacement startup publication"
- Revert "fix(lab): bound workspace snapshot scans"
- Resume legacy candidate adoption budget failures

### Fixed
- preserve artifact follow-up scope
- fix(agent-task): recover terminal Lab aggregates
- bound workspace snapshot scans
- diagnose replacement startup publication
- retire idle unowned stale leases
- prove ownership on non-Linux
- refresh stale controller before staging

## [0.310.3] - 2026-07-23

### Fixed
- scope provenance identity requirement
- downgrade stale-heartbeat running rows from active totals

## [0.310.2] - 2026-07-23

### Fixed
- preserve verified child build identity

## [0.310.1] - 2026-07-23

### Changed
- Give candidate adoption a bounded review budget
- Expand fuzz profiles in campaigns

### Fixed
- fix(agent-task): terminalize runs whose owner process is dead
- Fix runner refresh verification boundary

## [0.310.0] - 2026-07-23

### Added
- report controller-scratch bytes eligible by default vs override

### Changed
- split god-file into focused submodules

### Fixed
- fix(agent-task): parse changed files from patch content when metadata absent
- bound provenance environment payloads
- admit handoff when daemon identity is unavailable
- Fix Lab rig checkout root fallback

## [0.309.0] - 2026-07-23

### Added
- resolve show/watch by id via targeted indexed probes

### Changed
- Resume historical candidate adoption
- cover validation-only finalization leaves git_tracking unset

### Fixed
- converge controller-scratch retention and bound skip rows
- fix(agent-task): resume durable promotion checkpoints
- make module-surface test self-contained with grammar fixture
- fix(agent-task): integrate verified push tracking
- fix(agent-task): bind publication identity to commit
- fix(agent-task): restore validation-only finalization build
- recover Git-backed Lab reviews with snapshots

## [0.308.0] - 2026-07-23

### Added
- coalesce heartbeats and bound compact job-log projection
- feat(agent-task): hydrate finalize-pr recovery

### Changed
- Allow explicit interrupted adoption replacement
- Replay provider discovery failures durably
- Allocate adoption retries after recipe tail
- Resolve adoption attempts through Cook recipes

### Fixed
- correlate Lab artifacts across nested and flat job-id metadata
- pass git_tracking to validation-only finalization report
- accept prepared workspace provenance
- stop inferring AI model from disclosure text
- remove duplicate snapshot fixture fields
- fix(agent-task): track finalized review branch
- fix(agent-task): resolve Cook promotion ownership
- fix(agent-task): reconcile runner truth before cancellation
- fix(agent-task): restore logical terminal artifacts
- Fix durable fanout resume recovery
- dispatch campaign children with concrete workload, not parent profile

## [0.307.0] - 2026-07-23

### Added
- dedupe runner-exec mirrors and add list filters

### Changed
- Run refresh ancestry checks on runners
- Reuse changed-scope audit analysis

### Fixed
- resolve module paths for the extracted code_audit crate
- recover Lab reviews through controller snapshots

## [0.306.2] - 2026-07-23

### Fixed
- warn when advertised fixable findings apply zero edits

## [0.306.1] - 2026-07-23

### Changed
- consolidate canonical-JSON into homeboy-engine-primitives
- refactor(lab-runner): consolidate duplicated allowlist shell_arg

### Fixed
- recommend narrowest --skip-checks bypass on gate failure
- fix(agent-task): restore durable Cook retry baselines

## [0.306.0] - 2026-07-22

### Added
- register local command artifacts
- add safe prepared workspace updates
- resolve multi-extension capability ambiguity via composition metadata
- fire run-completion from the Lab runner directly with exactly-once delivery
- feat(agent-task): invoke provider-owned configured readiness

### Changed
- refactor(lab-runner): extract shared durable-stage tamper error constructor
- refactor(lab-runner): collapse repeated workspace-stage field decode boilerplate
- Preserve dry-run recovery result compatibility
- Report incomplete release recovery
- Stabilize concurrent Lab admission lease recovery
- refactor(lab-runner): extract shared durable-stage identity header check
- Make release recovery dry runs non-mutating
- Guard oversized explicit patch releases
- Surface release failure diagnostics
- Report durable release rollback state
- Diagnose unpushed sibling release tags
- remove the dead per-command ops_command_descriptor macro
- Clarify promotion provider contracts and schema errors
- expect commit-pinned refresh guidance
- Add isolated environments for Cook gates
- Keep agent-task payloads compact by default
- lock direct runner identity comparison
- test(agent-task): initialize provider readiness invocation

### Fixed
- Fix stale source snapshot fixtures
- keep snapshot inventory single pass
- require runner fleet convergence
- bound workspace lease metadata lookup
- fail closed on stale command binaries
- classify complete Git transport failures
- diagnose misplaced exec options
- fix(agent-task): validate fanout recipes before worktrees
- fix(agent-task): preflight fanout recipe collisions
- prevent stale recovery downgrades
- fix(agent-task): resume recoverable projected children
- prevent promotion pin starvation
- emit valid controller job retrieval commands
- fix(agent-task): scope Cook identity to fanout generation
- fix(agent-task): require readable patches before fanout resume

## [0.305.0] - 2026-07-22

### Added
- resolve {extension_path} in notification transport command argv

### Changed
- move test module to end of lib.rs for readable ordering
- move test module to end of lib.rs for readable top-to-bottom ordering

### Fixed
- resolve release version identity once and keep it atomic
- make source install/verify bounded and fail-closed instead of respawning homeboy
- re-materialize a reaped cook follow-up baseline worktree instead of failing the provider preflight

## [0.304.1] - 2026-07-22

### Changed
- remove redundant duplicate refactor test file
- replace audit-evasion string splits with sourced literals
- refactor(lab-runner): merge canonical_plan_digest into generic canonical_digest

### Fixed
- report invocation-accurate latest_run_id in cook result envelope
- report invocation-accurate latest_run_id in cook result envelope so orchestrators inspect the right run
- classify Cook remediation from durable executor
- harvest committed changes from durable source when attempt scratch workspace is reaped
- fix(agent-task): enforce non-empty used_for at render time and attribute Homeboy in tool disclosure
- keep raw exec output pipeable
- preserve Git identity for source snapshots
- ignore stale generated Composer locks
- keep scenario discovery side-effect free
- separate changelog and release attribution
- reconstruct adopted cook retry baseline
- attribute runner_id on resource lifecycle records

## [0.304.0] - 2026-07-22

### Added
- bound runner inspection latency with a reconcile-free view ([#9522](https://github.com/Extra-Chill/homeboy/pull/9522)) (by Chris Huber)

### Fixed
- attribute runner_id on resource lifecycle records (by Chris Huber)
- complete historical adoption remediation (by Chris Huber)
- route pre-cook runtime seal through FIFO admission queue so concurrent cooks queue instead of fail-fast (by Chris Huber)
- resume adopted cook review remediation (by Chris Huber)
- preserve the prepared workspace on retryable admission failure ([#9469](https://github.com/Extra-Chill/homeboy/pull/9469)) (by Chris Huber)

## [0.303.0] - 2026-07-22

### Added
- bound status generation ledger + add --generations detail flag ([#9478](https://github.com/Extra-Chill/homeboy/pull/9478)/[#9522](https://github.com/Extra-Chill/homeboy/pull/9522)) ([#9612](https://github.com/Extra-Chill/homeboy/pull/9612)) (by Chris Huber)

### Fixed
- preserve controller runtime pin across hosts ([#9611](https://github.com/Extra-Chill/homeboy/pull/9611)) (by Chris Huber)

## [0.302.0] - 2026-07-22

### Added
- lead status with an authoritative admission summary ([#9478](https://github.com/Extra-Chill/homeboy/pull/9478)/[#9522](https://github.com/Extra-Chill/homeboy/pull/9522)) ([#9609](https://github.com/Extra-Chill/homeboy/pull/9609)) (by Chris Huber)

### Fixed
- package component-owned artifacts ([#9583](https://github.com/Extra-Chill/homeboy/pull/9583)) (by Chris Huber)
- make reverse staging controller-owned ([#9581](https://github.com/Extra-Chill/homeboy/pull/9581)) (by Chris Huber)

## [0.301.2] - 2026-07-22

### Fixed
- materialize shared extension assets ([#9580](https://github.com/Extra-Chill/homeboy/pull/9580)) (by Chris Huber)
- filter internal reviewer evidence refs ([#9576](https://github.com/Extra-Chill/homeboy/pull/9576)) (by Chris Huber)

## [0.301.1] - 2026-07-21

### Fixed
- persist accepted runner identity before recovery ([#9573](https://github.com/Extra-Chill/homeboy/pull/9573)) (by Chris Huber)
- bind terminal Lab job before snapshot validation ([#9572](https://github.com/Extra-Chill/homeboy/pull/9572)) (by Chris Huber)
- skeleton_duplication requires shared name token, not just control-flow shape ([#9569](https://github.com/Extra-Chill/homeboy/pull/9569)) (by Chris Huber)

## [0.301.0] - 2026-07-21

### Added
- feat(agent-task): make the review dossier a composable form the AI fills ([#9537](https://github.com/Extra-Chill/homeboy/pull/9537)) (by Chris Huber)

### Changed
- Make detached Lab staging daemon-owned and durable ([#9566](https://github.com/Extra-Chill/homeboy/pull/9566)) (by Chris Huber)

### Fixed
- create the generic run for diagnostic-SSH exec so declared evidence attaches ([#9542](https://github.com/Extra-Chill/homeboy/pull/9542)) (by Chris Huber)

## [0.300.0] - 2026-07-21

### Added
- feat(agent-task): resume durable cook-batch finalization after coordinator exit ([#9532](https://github.com/Extra-Chill/homeboy/pull/9532)) (by Chris Huber)
- detect lossy policy projections ([#9530](https://github.com/Extra-Chill/homeboy/pull/9530)) (by Chris Huber)
- enforce public contract evidence ([#9456](https://github.com/Extra-Chill/homeboy/pull/9456)) (by Chris Huber)
- enforce accepted source provenance ([#9446](https://github.com/Extra-Chill/homeboy/pull/9446)) (by Chris Huber)

### Changed
- narrow same-scope-only artifact helpers to private (dead_code) ([#9535](https://github.com/Extra-Chill/homeboy/pull/9535)) (by Chris Huber)
- route git status --porcelain emptiness check onto status_porcelain helper ([#9529](https://github.com/Extra-Chill/homeboy/pull/9529)) (by Chris Huber)
- narrow same-file-only action_state helpers to private (dead_code) ([#9531](https://github.com/Extra-Chill/homeboy/pull/9531)) (by Chris Huber)
- route genuine git-toplevel/short-HEAD bypasses onto canonical helpers ([#9527](https://github.com/Extra-Chill/homeboy/pull/9527)) (by Chris Huber)
- consolidate provider-model resolution behind AgentTaskOutcome::selected_model ([#9460](https://github.com/Extra-Chill/homeboy/pull/9460)) (by Chris Huber)
- route accepted-handoff idempotency guard through canonical RunnerJobIdentity ([#9458](https://github.com/Extra-Chill/homeboy/pull/9458)) (by Chris Huber)
- Add durable controller daemon jobs ([#9457](https://github.com/Extra-Chill/homeboy/pull/9457)) (by Chris Huber)
- route validate_runner_job_snapshot through canonical RunnerJobIdentity ([#9452](https://github.com/Extra-Chill/homeboy/pull/9452)) (by Chris Huber)
- move cook test module to sibling file via #[path] ([#9449](https://github.com/Extra-Chill/homeboy/pull/9449)) (by Chris Huber)
- Reconcile stale runner generations and timed-out handoffs ([#9448](https://github.com/Extra-Chill/homeboy/pull/9448)) (by Chris Huber)
- extract lab-handoff reconciliation from lifecycle_ops god file ([#9441](https://github.com/Extra-Chill/homeboy/pull/9441)) (by Chris Huber)
- extract resource-policy classification and messages from god file ([#9279](https://github.com/Extra-Chill/homeboy/pull/9279)) ([#9439](https://github.com/Extra-Chill/homeboy/pull/9439)) (by Chris Huber)

### Fixed
- start Lab handoff lease at submission ([#9536](https://github.com/Extra-Chill/homeboy/pull/9536)) (by Chris Huber)
- close remaining run retention gaps ([#9528](https://github.com/Extra-Chill/homeboy/pull/9528)) (by Chris Huber)
- command_wrapper_bypass exempts sibling thin wrappers with different return contracts ([#9526](https://github.com/Extra-Chill/homeboy/pull/9526)) (by Chris Huber)
- stop parsing generic runner-exec stdout as an agent-task run-plan ([#9524](https://github.com/Extra-Chill/homeboy/pull/9524)) (by Chris Huber)
- let read-only retrieval read retained evidence past a stale admission daemon ([#9490](https://github.com/Extra-Chill/homeboy/pull/9490)) (by Chris Huber)
- finish remaining run directory callers ([#9489](https://github.com/Extra-Chill/homeboy/pull/9489)) (by Chris Huber)
- probe admission readiness before refresh reports success ([#9488](https://github.com/Extra-Chill/homeboy/pull/9488)) (by Chris Huber)
- close retained run lifecycle races ([#9461](https://github.com/Extra-Chill/homeboy/pull/9461)) (by Chris Huber)
- harden retained run ownership ([#9453](https://github.com/Extra-Chill/homeboy/pull/9453)) (by Chris Huber)
- default absent worktree-provider safety flags to permissive ([#7886](https://github.com/Extra-Chill/homeboy/pull/7886)) ([#9454](https://github.com/Extra-Chill/homeboy/pull/9454)) (by Chris Huber)
- reject manual release-owned version changes ([#9455](https://github.com/Extra-Chill/homeboy/pull/9455)) (by Chris Huber)
- validate the declared base before mutating the target worktree ([#9400](https://github.com/Extra-Chill/homeboy/pull/9400)) ([#9445](https://github.com/Extra-Chill/homeboy/pull/9445)) (by Chris Huber)
- enforce changelog provenance ([#9447](https://github.com/Extra-Chill/homeboy/pull/9447)) (by Chris Huber)
- honor component scope exclusions ([#9444](https://github.com/Extra-Chill/homeboy/pull/9444)) (by Chris Huber)
- preserve scoped GitHub attribution ([#9440](https://github.com/Extra-Chill/homeboy/pull/9440)) (by Chris Huber)
- bound retained run directories ([#9438](https://github.com/Extra-Chill/homeboy/pull/9438)) (by Chris Huber)

## [0.299.2] - 2026-07-21

### Fixed
- bypass hot policy for source management
- fix(agent-task): translate Lab run-plan paths
- align resource admission with the cheap command pressure threshold (#9432)
- exclude serialized run-plan JSON from remote argv path preflight (#9429)
- exempt rig source management from resource-policy admission (#9428)

## [0.299.1] - 2026-07-21

### Changed
- extract stop orchestration from daemon god file
- extract runner-file HTTP ops from daemon god file
- handle reverse-broker file transfer in the fixture (#9408)
- extract daemon-lease reconciliation from JobStore god file
- Enforce host-scoped Git identity before publication
- extract run_command action execution from controller actions god file

### Fixed
- ignore execution-resolved build_artifact in release-set drift guard
- skip excluded content when detecting nested Git metadata (#9395)
- fix(agent-task): stage Lab retry handoffs
- fix(agent-task): reconcile terminal lifecycle provider model from aggregate
- keep gitignored .homeboy out of the synthetic snapshot baseline (#9399)
- Fix explicit stale live lease adoption
- fix(agent-task): persist fanout run-plan batch record for status resolution
- preserve Cook candidate when post-provider handoff fails (#9377)
- bind pre-acceptance recovery job from planned execution record (#9382)
- persist observations outside runtime home
- preserve reconciled provider model
- redact visual-compare artifact paths in reviewer-facing output
- resume gates for applied promotions

## [0.299.0] - 2026-07-21

### Changed
- extract JSON field-access helpers from controller actions god file
- match runner terminal events by canonical identity, not raw JSON equality
- extract contract example builders from god file
- consolidate Lab runner-job identity into one canonical type
- refactor(lab-runner): extract workspace listing/snapshots from sync god file
- extract provider-config assembly from dispatch_plan god file
- extract prompt-spec parsing from dispatch_plan god file
- source cross-boundary reachability from Language, not hardcoded
- Restore formatting gate on main
- source inline test-region marker from Language, not hardcoded
- Materialize versioned runner runtime generations
- Resume Cook promotion after destination movement
- Bind lab execution to immutable job runtime bundles
- route promotion lab-offload provenance through the canonical runner-id accessor
- delegate finalization git_output to canonical run_git
- single source of truth for the candidate-adoption recovery marker
- dedup command_wrapper_bypass onto shared walker cfg_test_regions
- Reconcile idle stale runner generations
- extract pre-execution failure handling from cook.rs

### Fixed
- make cook --placement lab rejection actionable (#9373)
- fix(artifact-origin): return actionable 404 diagnostic for unresolvable paths
- keep a durable job recoverable when the daemon poll connection drops (#7928)
- compare source candidate against installed target, not itself
- resolve finalized promotion artifacts
- fix(agent-task): admit fanout run-plan child cooks to Lab (#9375)
- reconcile daemon generation ownership
- stage Lab handoff before preacceptance
- resolve and validate the fanout backend before execution (#7717)
- rotate refresh for retained generations
- keep recovery readers bounded
- reconcile draining runtime generations
- preserve runner provenance for daemon jobs
- persist verified runner selection
- reconnect missing admission sessions
- allow rolling refresh past Cook pins
- near_duplicate skips all-test-code scaffolding groups
- bind pending Lab handoff before snapshots
- prepare cook transport before runtime pin
- persist configured rotation model on the initial cook attempt (#9013)
- supervise durable artifact origins
- preserve accepted Lab handoff during run-plan
- duplicate_function treats inline cfg(test) fixtures as test code
- auto-detect bump from conventional commits instead of failing on 'none' (#7598)
- preserve foreground daemon job binding
- vacuous_test does not flag tests behind a product glob import
- constant_bypass_literal only attributes reachable cross-crate constants
- fail closed when --head deploys a different commit than the invocation checkout (#7599)
- align lifecycle fixtures with terminal invariants
- unused_parameter ignores type-path segments misparsed as params
- preserve job ownership across generation rotation
- allow read-only agent-task cooks to skip the verify gate (#7608)
- dead_code recognizes serde/clap attribute helper references
- command_wrapper_bypass only attributes reachable cross-crate helpers
- admit runner-pinned cook coordination under CPU load
- bind foreground Lab handoffs
- command_wrapper_bypass skips inline #[cfg(test)] blocks
- constant_bypass_literal skips inline #[cfg(test)] blocks
- Fix lost Lab job and runner lease reconciliation
- reconcile runner admission before handoff
- reconcile retained daemon generations
- distinguish missing controller job identity from mismatch (#9240)
- dedup findings by fingerprint and surface fixability in audit issue bodies
- allow colon-bearing reviewer commands
- give Lab snapshot job-identity binding a single owner
- reclaim dead controller admission owners
- start Lab handoff lease at submission

## [0.298.1] - 2026-07-20

### Changed
- extract candidate adoption from cook.rs
- extract terminal-runner projection from lifecycle_ops
- extract candidate-adoption lifecycle from lifecycle_ops
- extract transport-proxy recovery from lifecycle_ops

### Fixed
- repoint audit source_policies at extracted homeboy-code-audit crate
- admit warm runner-pinned cook coordination
- fix(lab-runner): parse noisy runner identity output

## [0.298.0] - 2026-07-20

### Added
- detect raw commands that bypass a thin-wrapper helper (#9236)
- detect literals that bypass an existing named constant (#9233)
- detect skeleton-duplicate functions (#9217)

### Changed
- weekly full-tree audit debt sweep that files tracking issues
- Bind Lab snapshot identity before validation
- Canonicalize recoverable cook patch artifacts
- Allow zero-downtime runner daemon upgrades
- Preserve managed cook retry workspace identity
- Queue concurrent cook controller admission
- cap skeleton-duplicate group size to cut idiomatic noise
- Continue authorized dirty candidates through Lab Cook
- Supervise candidate adoption gates
- share one scheduler-side Git runner
- resolve a task's declared source root in one place

### Fixed
- fix(lab-runner): ignore session sidecars
- fix(lab-runner): migrate generation registry identity
- remove duplicate Lab snapshot binder
- preserve gate feedback baseline (#9204)
- ignore runner metadata in preflight
- bind Lab snapshot job identity
- fix(lab-runner): scope synthetic snapshot cleanliness check to source paths
- make snapshot identity portable
- consume Lab admission on exec handoff
- preserve symlinked runtime closure
- add missing VerifyGateOptions fields in promotion provider test
- report canonical GitHub release URL
- materialize local executor dependencies
- fix(test-support): set git identity in fixture command helpers
- persist provider execution reservations (#9180)
- generate evidence-backed review dossiers (#8058)
- honor source build identity (#4466)
- isolate inherited gate failures (#8964)
- canonicalize release-set attachment identity
- retry against the managed worktree, not a cleaned-up baseline
- fix(lab-runner): project explicit runner terminal status
- fix(agent-task): exclude runner metadata from provider deltas

## [0.297.2] - 2026-07-20

### Changed
- Lease runner admission reservations
- push struct definition-finding down to language extensions

### Fixed
- persist attempts before baseline staging
- normalize agent task log events
- recover cooks after preflight failure
- report actionable Lab readiness
- exclude Homeboy runner metadata from candidate patches
- fix(lab-runner): bind tracked unresolved symlinks in workspace content hash

## [0.297.1] - 2026-07-20

### Changed
- Bound artifact staging filenames
- collapse ReleaseStepResult defaults via homeboy refactor collapse-defaults
- Make runner binary selection workflow-safe
- Diagnose actual stale runner identity drift
- Support coherent multi-ref release-set deploys
- Preserve runner success without durable run projections
- prove agent-task record health stays bounded with many malformed records
- extract daemon lease staleness/freshness logic into daemon_lease
- bound controller runtime fixture costs
- extract follow-up baseline materialization from cook.rs into cook_baseline
- Recover lease-bound daemon stops after rebuild
- extract promotion/finalization from cook.rs into cook_promotion
- run daemon file-API tests against the real workspace-root provider
- run daemon /exec result tests against the real driver in lab-runner

### Fixed
- preserve redacted release test failure evidence
- bound extension ready_check recursion with a re-entry guard
- stop leaking fixture-script tempdirs via .keep() (#9173 follow-up)
- skip release-asset resolution in read-only check/dry-run
- fix(test-support): sweep leaked hb-test-* tempdirs on startup (#9173)
- project adoption through cook status
- consume release asset after release build cleanup
- reject out-of-contract remote advance during finalization
- rebuild cook baseline on retry
- deny executor git push from the attempt checkout
- fix(lab-runner): update refresh rollback tests to the current API
- skip remote-path validation for read-only check/dry-run
- persist candidate adoption progress
- derive AI disclosure metadata from the selected model
- make git workspace materialization atomic so partial clones are never reusable
- stop cook retries before provider dispatch
- prefer Homeboy worktree records for cook
- ignore generated .homeboy-build manifests in duplicate scan
- make runner job cancellation idempotent
- preserve the primary test result when the failure sidecar is malformed
- dedupe direct Lab admission handoffs
- authorize exact chained promotion baselines
- harvest filesystem snapshot candidates
- skip fully-local refs when hydrating controller bundle commits
- bind changed-scope Rust module filters to the owning crate
- Fix Lab terminal evidence correlation
- make refresh replacement atomic
- stop exact stale runner daemon owner

## [0.297.0] - 2026-07-20

### Added
- add 'collapse-defaults' subcommand — inverse of propagate (#9102)

### Changed
- extract execution-budget accounting from cook.rs into cook_budget
- adopt AgentTaskWorkspace::default() at the last full-spelled sites
- add ReleaseStepResult::default() and drop construction boilerplate
- make language dispatch generic, not Rust-pinned

### Fixed
- repair latent homeboy-core symbol-graph, version, and daemon /exec tests
- preserve explicit runner exec identity
- durably accept the controller Lab handoff on a detached direct-daemon exec
- stop changed-scope Lab bundle hydration from over-fetching unrelated history
- snapshot partial clone worktrees
- repair five more latent lab-runner tests at their root causes

## [0.296.3] - 2026-07-20

### Changed
- refactor(lifecycle-contract): add ArtifactRecord::default() and drop construction boilerplate
- derive Default for RunRecord and drop construction boilerplate

### Fixed
- update three lab-runner tests that drifted from current behavior
- align scheduler attempt-workspace tests with the retention policy

## [0.296.2] - 2026-07-19

### Changed
- drop legacy artifact promotion
- Resolve Lab runner executable build identity

### Fixed
- Fix fuzz workload environment providers

## [0.296.1] - 2026-07-19

### Changed
- add AgentTaskArtifact::default() and drop construction boilerplate

## [0.296.0] - 2026-07-19

### Added
- add ergonomic invalid_argument constructors and migrate homeboy-fuzz

### Changed
- add AgentTaskOutcome::default() and drop construction boilerplate

### Fixed
- repair latent homeboy-cli surface tests broken by crate extraction
- retain mirrored fuzz artifact bytes
- project bench environment into rig workloads
- reconcile imported agent task artifacts idempotently

## [0.295.0] - 2026-07-19

### Added
- detect cross-name duplication — same body under different names (#9074)

### Changed
- replace pr_refresh's local git_output with git::run_git_output
- add git::output_allow_empty and consolidate the -C keep-empty git_output family

### Fixed
- preserve internal snapshot symlinks

## [0.294.1] - 2026-07-19

### Changed
- replace two duplicate git_output helpers with core::git::output_optional
- derive Default for RunnerJobLifecycleMetadata and collapse redundant field constructions
- centralize run terminality on AgentTaskRunState::is_terminal()
- Authenticate failed pre-provider candidate recovery
- centralize the untyped stale-running metadata keys behind constants and accessors

### Fixed
- keep a runner-owned retry portable instead of failing the Lab handoff
- stamp finished_at for CandidateRecoverable terminal runs in set_run_state
- isolate Lab snapshot metadata failures
- harden the run-state projection invariant and stop tests from forging divergent records
- publish authenticated external adoptions
- Fix aligned Lab cook readiness
- prefer controller attempt plan in Lab handoff

## [0.294.0] - 2026-07-19

### Added
- make the exec idempotency key an explicit controller-asserted field
- report retained storage
- close the exec enqueue-time race with an atomic durable-run-id dedup guard

### Fixed
- ignore runner staging in snapshot cleanliness
- register the component-script runner in every runner-dependent deps test
- make controller-to-daemon submission durably idempotent
- use one Lab routing argument in reverse cook fixture
- account for artifact cleanup outcomes
- tolerate transient Lab snapshot paths
- fix(agent-task): await detached handoff aggregate
- preserve cook attempts during Lab transport readiness
- adopt equivalent retried cook attempts
- converge orphaned controller scratch lifecycle
- converge task build artifacts after runs
- let immutable adoption bypass patch selection
- isolate three agent-task lifecycle tests from shared runtime state

## [0.293.0] - 2026-07-19

### Added
- make daemon /exec idempotent on the controller durable run id (#8966)

### Changed
- Prevent runtime refresh from mutating symlink sources
- move workspace-content identity spec into the source-snapshot contract

### Fixed
- validate committed candidate file sets

## [0.292.0] - 2026-07-18

### Added
- record candidate model during adoption

### Changed
- extract api-jobs data types into homeboy-api-jobs-contract
- extract source-snapshot data types into homeboy-source-snapshot-contract
- fix pre-existing rustfmt drift in agent_tasks.rs
- extract component model + config into homeboy-component-contract
- re-extract command-invocation contract clobbered by extension PR
- Align Lab snapshot Git provenance
- extract gate/plan/proof data cluster into homeboy-gate-contract
- extract execution-contract types into homeboy-execution-contract
- Reserve direct Lab daemon admission
- Preserve runner pre-spawn diagnostics
- relocate artifact-ref types into homeboy-artifact-ref-contract off observation
- extract run-lifecycle record contract into homeboy-run-lifecycle-contract
- Materialize Git snapshots as exact runner worktrees
- extract homeboy-extension crate from core (~127 files)
- sink URI codec primitives into engine-primitives to break execution_contract cycle
- Resume exact checkpointed promotion candidates

### Fixed
- centralize reserved runner-workspace paths so content-hash algorithms cannot drift
- converge successful Lab reconnects
- retry disappeared runtime promotion leases
- preserve adoption provenance through finalization
- preflight incremental snapshot commands
- register extension providers in deps integration tests
- bound incremental snapshot preparation
- preserve oversized terminal daemon jobs
- publish recovered candidate adoptions
- adopt exact unpushed candidate destinations
- give runner exec --run-id a generic run instead of an agent-task lookup
- exclude broker inputs from snapshot identity
- align cook placement/runner rejection with clap exclusivity
- stamp agent-task retry replacement runs with the current controller runtime
- resolve run record for Lab-offloaded retry instead of shipping unrunnable args
- preserve v3 snapshot executable capability

## [0.291.5] - 2026-07-18

### Fixed
- recover expired handoff candidate adoption

## [0.291.4] - 2026-07-18

### Changed
- Preserve source identity across SnapshotGit runner builds
- Allow adoption from orphaned cook recipes
- extract command-invocation contract into homeboy-command-contract
- Recover orphaned cook recipes
- group contract crates under crates/contracts/
- Isolate Lab rig registries per job
- Keep runner-only upgrades pinned to controller identity

### Fixed
- resolve recorded cook adoption attempts
- parse raw snapshot commit messages
- Fix mirrored patch artifact promotion
- preserve accepted Lab handoffs across controller session loss
- don't collapse an empty patch with real work evidence to NoOp
- promote Lab artifacts via artifact runner provenance after reconnect

## [0.291.3] - 2026-07-18

### Changed
- Make runner reconnect failure converge
- Scope runs show mirror refresh
- Render Lab commands safely (#8949)
- Add file evidence I/O context
- Bound Lab subprocess provenance metadata
- type durable Lab handoff authority

### Fixed
- retry daemon health probe through transient startup on reconnect
- keep every cook-batch fanout coordinator controller-owned
- make a fresh, idle remote daemon recoverable by reconnect
- classify dropped SSH materialization transport as retryable
- Fix canonical Lab run label resolution

## [0.291.2] - 2026-07-18

### Changed
- Allow adoption after transport failures
- Add explicit runner lease recovery
- Preserve authoritative Lab runner sessions
- Add exact recovery for PID-less daemon jobs
- Instrument capacity-queued child failures
- Support force-added ignored promotion candidates
- Persist typed pre-spawn runner failure evidence

### Fixed
- gate Lab dispatch on authoritative availability not bare connected flag
- cancel queued runner reservations
- persist authoritative candidate paths (#8935)
- Fix agent task child capacity admission

## [0.291.1] - 2026-07-18

### Changed
- split two more test god-files into tests/ dirs
- Cancel queued runner proxies with strict identity
- relocate extension readiness + hook hygiene build (final extraction prep)
- split 4812-line agent_task_lifecycle test god-file

### Fixed
- recover expired pidless daemon reservations
- reap cancelled process groups
- stop changed-scope test gate failing on pure relocations
- bound durable daemon job history
- retain accepted Lab handoffs
- validate durable declared release artifacts
- match durable declared release artifacts

## [0.291.0] - 2026-07-18

### Added
- extract homeboy-release crate (deploy+release, ~42k LOC); workspace green
- extract homeboy-review crate; workspace green
- extract homeboy-stack crate; workspace green
- extract homeboy-upgrade crate; workspace green

### Changed
- route deps-provider extension execution through the component-script hook
- invert component-build execution behind a provider hook
- relocate extension update-check + is_git_url utils to core
- relocate build artifact-path resolution to core
- invert component-script execution behind a provider hook
- move the lint result cluster to homeboy-extension-contract
- invert core->deploy/release edges behind ReleaseProvider hook
- move the top-level test result cluster to homeboy-extension-contract
- move CiContext to homeboy-extension-contract
- Preserve explicit runner admission
- move test drift + run/baseline result types to homeboy-extension-contract
- add homeboy-release-contract; move release/deploy state types down
- move test parsing-result types to homeboy-extension-contract
- move TestCounts + TestScopeOutput to homeboy-extension-contract
- move test-analysis types to homeboy-extension-contract
- Recover direct runner sessions at admission
- Add bounded shared Cargo target retention
- relocate extension execution-context resolution to core
- Add pin-aware controller runtime retention
- Recover transient SSH workspace materialization failures
- Isolate aggregate cleanup root resolution
- extract homeboy-rig crate (~15.3k LOC out of core)
- relocate extension scope + invocation-context glue to core
- relocate the extension manifest store to core (extension_store)
- sever stay-in-core rig edges (homeboy-rig extraction prep)
- move the TraceResults type to homeboy-extension-contract
- move rig state snapshot types to homeboy-lifecycle-contract
- extract homeboy-refactor crate (~22.7k LOC out of core)
- move trace preview metadata types to homeboy-extension-contract
- sever the 2 extension->refactor prod edges (homeboy-refactor prep)
- move pure trace parsing types to homeboy-extension-contract
- move the top-level bench result cluster to homeboy-extension-contract
- extract homeboy-agents crate (~89k LOC out of core)
- move bench metric-preset + distribution types, unblocking the top-level result cluster
- move bench responsiveness types to homeboy-extension-contract
- move ArtifactRecord to homeboy-lifecycle-contract (joins ArtifactViewerLink)
- move bench gate types + evaluation to homeboy-extension-contract

### Fixed
- persist declared release artifacts before packaging
- bound durable daemon job retention
- declare windows-sys dep for homeboy-agents crate
- preserve runner session health budgets
- Fix authoritative activity lifecycle reconciliation
- Fix controller pinning in dependent tests
- expire abandoned local child reservations
- stabilize Lab controller session identity
- emit valid task worktree cleanup commands
- delete branches proven merged by cleanup
- preserve nested Lab runner context
- preserve root-anchored snapshot excludes (#8862)
- retain executed test failure results
- continue task worktree cleanup after removal failure
- honor explicit runner during resource preflight
- recover staged runner metadata writes
- compare runner doctor build identities
- render nested review fallback commands
- reuse runner session during provider preflight
- make runner and placement exclusive
- wait for contended Lab reconnect handoff
- recover transient Lab metadata writes

## [0.290.0] - 2026-07-17

### Added
- incrementally materialize workspace snapshots

### Changed
- move bench artifact types + ArtifactViewerLink to contract crates
- Preserve authoritative runner status through Lab offload
- move bench diagnostic + phase-event types to homeboy-extension-contract
- Bind daemon-stop recovery to the authoritative lease
- move TransformRule/TransformSet to homeboy-refactor-contract
- relocate fix_local_permissions out of deploy — fully severs extension build -> deploy
- relocate observation timeline into homeboy-lifecycle-contract
- sever bench-matrix and lab-workspace-provenance agent edges
- Adopt existing commits as agent-task candidates
- Preserve runner identity through Lab cook handoff
- relocate tag-gap provenance out of deploy so extension build stops depending on deploy

### Fixed
- remove duplicate candidate_ref in AgentTaskPromotionOptions test initializers
- add candidate_ref to AgentTaskPromotionOptions test initializers
- use product build identity
- gate stale daemon replacement on typed work evidence
- preserve durable cook identity across admission retries
- expose typed agent task execution states
- verify no-op cook candidates
- keep Lab run plans local

## [0.289.3] - 2026-07-17

### Changed
- Make package-only release recovery executable

## [0.289.2] - 2026-07-17

### Changed
- move pure bench result types to homeboy-extension-contract
- move ExtensionCapability enum + descriptor to homeboy-extension-contract
- invert activity report's agent-task source behind a hook

### Fixed
- route workspace Rust tests by package
- replace idle stale Lab daemons safely

## [0.289.1] - 2026-07-17

### Changed
- move ExtensionManifest data model into homeboy-extension-contract
- point extension lint/test at homeboy-refactor-contract for AppliedRefactor
- carry durable agent-task plan opaquely through core lab routing
- use a local dispatch identity in daemon patch-capture
- establish homeboy-refactor-contract crate keystone
- split structured-sidecar types from behavior into homeboy-extension-contract
- carry agent-task config types opaquely in core config + component

### Fixed
- reuse clean snapshots for agent task retries
- consume Lab runner intent at handoff boundary
- stop force-offloading cheap commands on a merely warm machine

## [0.289.0] - 2026-07-17

### Added
- flag bare #[ignore] attributes that carry no reason
- detect redundant test wrappers that only re-run another test
- flag signature-only and discarded-call tests as vacuous
- propagate agent-task execution deadlines

### Changed
- carry agent-task request opaquely in runner execution envelope
- move ExtensionDiagnosticsConfig to homeboy-extension-contract
- move extension capability structs to homeboy-extension-contract
- move NotificationTransportConfig to homeboy-extension-contract
- invert worktree gate-feedback baseline edge behind a hook
- move AutofixVerifyConfig to homeboy-extension-contract
- invert proof loop-spec-validation edge behind a hook
- Queue busy Lab cooks with crash-safe replay
- move CI config types to homeboy-extension-contract
- move FuzzConfig/FuzzWorkloadConfig to homeboy-extension-contract
- invert controller-runtime pin-reference edge behind a hook
- extract lifecycle/artifact contract types into homeboy-lifecycle-contract
- move trace config types to homeboy-extension-contract
- rename RunnerWorkload*/RunnerHandoff* types to LabRunner* in lab-contract
- move 27 manifest toolchain-config types to homeboy-extension-contract
- Preserve direct SSH sessions through Cook handoff
- Pin cook execution before controller admission
- move contract-producer + materialization-source types to homeboy-extension-contract
- move 11 pure capability/config types to homeboy-extension-contract
- rename homeboy-runner crate to homeboy-lab-runner
- extract issue reconciliation into a homeboy-issues crate
- move TestDriftConfig to homeboy-extension-contract
- remove silently-dead grammar/import tests
- extract code_audit into the homeboy-code-audit crate
- move action-type enums + manifest_action_config to homeboy-extension-contract
- Recover terminal phantom runner activity
- document why keychain/auth integration tests are ignored
- move update_output + SourceMetadataRepair to homeboy-extension-contract
- move extension exec/version/compat contract types to homeboy-extension-contract
- remove signature-only no-op tests and a redundant wrapper
- Harden controller admission locking across platforms
- establish homeboy-extension-contract crate keystone
- extract the fuzz subsystem into a homeboy-fuzz crate
- Reuse accepted runner session during Homeboy refresh
- Make detached artifact reconciliation idempotent
- fold preview ingress/client into homeboy-tunnel crate
- sever code_audit's plan and defaults deps on homeboy-core
- Resolve extension artifacts for exact refs
- remove worthless call-and-discard smoke tests in git::changes
- extract the runner subsystem into a homeboy-runner crate
- make code_audit self-contained for log_status and is_zero
- relocate artifact-ref URI schemes into homeboy-engine-primitives
- Verify exact-ref deployment artifacts
- Reconcile expired detached Lab handoffs
- Bound Lab runner doctor probes
- relocate changed-since git file scoping into homeboy-engine-primitives
- Align agent-task recovery with runner status

### Fixed
- preserve SSH snapshot failure evidence
- own Windows dependency in homeboy-core
- stabilize runner refresh reconnect
- add active_job_recovery_evidence to RunnerStatusReport test initializers
- preserve explicit agent runtime identity
- accept external release assets during recovery
- Fix stale controller admission recovery
- Fix runner doctor probe watchdog cleanup
- Fix Windows shell for release recovery builds
- publish GitHub releases after asset verification
- keep activity reads state-neutral
- Fix terminal run cleanup ownership
- fail closed for extension lifecycle setup and pins
- unify extension invocation context
- enforce configured audit source roots
- allow hot-controller Lab fanout coordination
- Fix persistence for admission failures
- Fix complete asset recovery and ancestry validation

## [0.288.13] - 2026-07-17

### Changed
- Isolate direct SSH controller sessions

### Fixed
- fix(agent-task): mark terminal status liveness
- declare shared rig template roots

## [0.288.12] - 2026-07-17

### Changed
- relocate phase_timing primitive into homeboy-engine-primitives
- invert audit compiler-warning detection behind a provider hook
- invert audit grammar-source resolution behind a provider hook
- move ExtensionPhaseTiming value type into the audit contract

### Fixed
- Fix recovery manifest cleanup before finalization

## [0.288.11] - 2026-07-17

### Changed
- self-register Runner as a config entity
- Recover legacy controller runtime pins
- route daemon file-API workspace-root lookup through a hook
- Restore runtime manifest compilation
- relocate broker auth from runner into core
- invert audit fingerprint-script fallback behind a provider hook
- Add canonical rig materialization contract
- Make runtime catalog identity authoritative
- route daemon /exec runner process driver through a hook
- reuse generic cook batch scheduler
- invert audit component resolution behind a provider hook
- Keep cleanup categories independent outside Git checkouts
- import grammar directly from engine-primitives in audit signature extraction
- Activate the installed controller generation after upgrade
- route trace canonicality lab-workspace check through the provenance hook
- invert audit fixability planning behind a provider hook
- Recover controller-retained agent task artifacts
- move signature extraction into code_audit to break refactor cycle
- Make controller runtime pins immutable and recoverable
- relocate remote-shell env helpers into engine-primitives
- route hygiene workspace snapshot through a hook
- Continue controller actions through Lab replay
- Resume detached Lab cook finalization
- Recover legacy patches through canonical runner artifacts

### Fixed
- Fix committed NoOp candidate finalization
- scope runner recovery to actionable patches
- make resolved runtime catalog authoritative
- baseline dirty Cook candidates before dispatch
- recover cargo-dist releases
- support private binary recovery
- Fix remote Lab cleanup connection resolution
- verify refreshed runner daemon rotation
- Fix stale runner daemon recovery
- scope release recovery concurrency by tag
- green the default code_audit test tier
- Fix managed Lab runner handoff routing
- fix(agent-task): pin verified base snapshots
- refresh idle stale runner daemons

## [0.288.10] - 2026-07-17

### Changed
- move CodeAuditResult schema into homeboy-audit-contract

### Fixed
- pin fresh runs to submitting controller

## [0.288.9] - 2026-07-16

### Changed
- route agent-task runner continuation through a hook
- move Finding value types into homeboy-audit-contract (#8425)
- import Language from primitives, not via code_audit::conventions (#8425)
- move AuditFinding vocabulary into homeboy-audit-contract (#8425)
- Unify scheduler attempt cleanup ownership
- import AuditConfig direct from the contract in extension manifest (#8425)
- import extension's engine primitives direct from the crate (#8425)
- import HomeboyFinding direct from the homeboy-finding crate (#8425)
- Persist recoverable promotion checkpoints
- invert code_audit's observation-store reads behind a provider hook (#8425)
- route daemon exec-prep + job cancellation through runner hooks
- Recover legacy artifacts through mirrored runner evidence
- fail loudly when a prepared release does not publish
- Make Lab batch handoff durable
- relocate validation_dependency_ids from runner into core hygiene
- import code_audit's component config types direct from the contract (#8425)
- relocate agent_task_lifecycle_event from runner into core
- move test-mapping config schema into homeboy-audit-contract (#8425)

### Fixed
- Fix Lab cook child placement forwarding
- reconcile stale daemon lease stops
- add runner_job_cancel to the test FakeProvider
- publish GitHub Release on recovery path
- resume pinned agent-task runtimes
- preserve detached runner artifact provenance

## [0.288.8] - 2026-07-16

### Changed
- invert upgrade->runners boundary via provider hook (stage 2)
- import code_audit's engine primitives direct from the crate (#8425)
- invert code_audit's extension-manifest loading behind a provider hook (#8425)
- break core<->runner type cycles ahead of runner extraction

## [0.288.7] - 2026-07-16

### Changed
- route runner_artifact_content through the evidence hook
- repoint code_audit imports to homeboy-audit-contract + primitives (#8425)
- remove dead legacy typed-artifact runner fallback
- move fingerprint output schema into homeboy-audit-contract (#8425)
- route failure_recording artifact download through evidence hook
- Stabilize parallel Lab runner handoffs
- invert agent-task-scheduler->runner lab-workspace verify via hook
- extract homeboy-audit-contract crate (audit config schema) (#8425)
- Mirror detached artifacts for promotion
- Reconcile accepted Lab jobs and portable patch artifacts
- invert api_jobs->runner job-preparation via provider hook

### Fixed
- map ErrorCode::RuntimePromotionContended in exit_code_for_error
- serialize concurrent Lab provider refresh

## [0.288.6] - 2026-07-16

### Changed
- extract is_test_path primitive, sever the extension->code_audit cycle (#8425)
- invert runs_service->runner evidence via provider hook

### Fixed
- Fix controller ownership of Lab task plans

## [0.288.5] - 2026-07-16

### Changed
- Project recovered Lab artifacts during reconciliation
- move RunnerArtifactRef to runner-contract
- move edit_op + edit_op_apply into homeboy-engine-primitives (#8425)
- eliminate 3 core→runner behavioral edges via contract relocation
- Support transformed archive package coverage
- move Language primitive into homeboy-engine-primitives (#8425)
- move remote-runner artifact-path check to execution_contract

### Fixed
- fix(agent-task): materialize recovered Lab artifacts
- Fix durable promotion placement
- Fix recovered Lab artifact promotion paths
- Fix detached Lab result reconciliation

## [0.288.4] - 2026-07-16

### Changed
- compile all workspace test targets to catch crate-extraction orphans
- move runner workspace sync types to runner-contract (stage 4)
- move lab-capability cluster to runner-contract (stage 3)
- move runner capability tool types to runner-contract (stage 2)
- introduce homeboy-runner-contract crate (first runner-decouple cut)
- extract homeboy-tunnel feature crate from core
- remove 5 verified-dead public functions (#8425)

### Fixed
- fix(agent-task): preserve controller plan ownership
- Fix recovered Lab artifact status reporting
- restore core test compilation broken by tunnel extraction (#8488)
- fix(agent-task): reconcile malformed lifecycle records
- fix(agent-task): hydrate Lab terminal aggregates
- fix(agent-task): resume reconciled cook lifecycle
- OrphanedInternal check must ignore comment/string call mentions
- dead-code scan must keep serde/clap attribute-string fn references
- reconnect dead daemon leases
- switch controller generations without draining work

## [0.288.3] - 2026-07-16

### Changed
- Build declared artifacts before release packaging

### Fixed
- dead-code detector ignores comment/string mentions in reference scan
- Fix cook Lab handoff ownership

## [0.288.2] - 2026-07-16

### Changed
- remove dead engine::validate_write module (#8425)
- extract homeboy-triage feature crate from core
- move the grammar parsing engine into homeboy-engine-primitives (#8425)

### Fixed
- require declared build artifact
- fix(agent-task): preserve selected model in Lab plans

## [0.288.1] - 2026-07-16

### Changed
- bind prepared payloads to projects
- Support layered local gate-feedback remediation
- move detail_output + validation into homeboy-engine-primitives (#8425)
- Add lease-safe forced daemon stop
- move local_files + codebase_scan into homeboy-engine-primitives (#8425)

### Fixed
- fix(agent-task): resolve retries from controller plans
- restore core test compilation
- correct create() path in decomposed connection test
- fix(agent-task): project verified timeout patches

## [0.288.0] - 2026-07-16

### Added
- ref-aware changed-since comparison with stable finding identity

### Changed
- Route fanout child cooks to Lab
- Prepare Lab runners before pinning cook runtime
- decompose connection god-file into submodules (rebased)
- Carry gate-feedback candidates through remediation

### Fixed
- restore extracted core verification
- doc-drift only claims anchored or multi-segment dir paths
- correct core_fingerprint/artifact_portability tests for crate layout

## [0.287.0] - 2026-07-16

### Changed
- move engine::baseline into homeboy-engine-primitives (#8425)
- relocate refactor_primitive from engine to refactor (#8425)
- split TaggedEditOp fixer-glue out of engine::edit_op (#8425)
- relocate Language primitive from code_audit to engine (#8425)
- relocate release_download from deploy to git (#8425)
- Recover late Lab agent-task aggregates
- Persist local cook rotation model
- Persist aggregate-sourced promotion state
- decompose secrets god-file test module into submodules
- refactor(api_jobs): decompose god-file test module into submodules
- decompose homeboy_refresh god-file test module into submodules
- decompose execution god-file test module into submodules
- extract homeboy-cli crate (command layer, ~142k LOC)
- extract homeboy-core crate (the 484k-LOC engine)
- decompose route god-file into submodules
- Preserve controller plan identity across detached Lab retries
- decompose agent_task_finalization god-file into submodules
- decompose lab_workspaces god-file into submodules
- normalize homeboy::core absolute paths to crate:: in core
- remove core test edges into cli_surface/commands
- Make runner refresh transactional
- Honor authorized dirty Lab snapshots
- Recover runner refresh after daemon stop transport failure
- decompose worktree god-file into submodules
- Introduce reusable immutable component deployment payloads
- Unify Lab-offloaded agent-task observability
- invert lab-runner hint edges off command_contract
- repoint core test lab-type imports to core::lab_contract
- decompose runs_service god-file into submodules
- Recover stale runner split views safely
- Isolate harvest context across parallel cook batches
- extract homeboy-lab-contract crate, break core<->command_contract cycle

### Fixed
- Fix detached Lab handoff recovery
- restore root product metadata
- align automatic release bump with policy
- restore workspace test compilation after the crate splits
- Fix promotion verification socket paths
- avoid unrelated test-target compilation
- restore source build identity
- Fix cross-platform Lab snapshot hashing
- make binary releases authoritative
- persist typed daemon job projection
- Fix detached Lab cook ownership
- fix(agent-task): attach late Lab artifacts
- retain accepted job identity (#8126)
- import guard_stale_primary_at_head in planner tests
- fail closed when release plans against a stale checkout
- Fix runtime promotion subprocess lease handoff
- fix(agent-task): persist durable cook continuations
- Fix selected runner binary promotion panic
- fail changed-scope gate when source changed but zero tests selected
- materialize controller Lab run workspace
- Fix split-placement provider lifecycle identity
- Fix Lab handoff result reconciliation
- Fix agent-task Lab run ownership materialization
- honor --skip-build-validation for package completeness
- don't refuse warm-machine commands in CI or advertise absent Lab

## [0.286.8] - 2026-07-15

### Changed
- Keep detached Lab workloads alive after SSH handoff
- break secret_env_plan <-> env_materialization_plan cycle
- extract contract export writing + fix dispatch marker
- extract runner-exec artifact promotion into core
- extract agent-task config/policy types into leaf module
- Finalize clean committed branches
- extract bench artifact persistence into core service
- recover cycle-break cuts 2-4 (policy relocate, projection move, path-materialization leaf)
- Recover provider rotation from incompatible scratch indexes
- Preserve managed workspaces across agent-task retry
- extract artifact preview/capture + runner-attach into core
- Remove terminal legacy agent-task backfill
- Finalize committed manual branches

### Fixed
- distinguish missing command-status fixture from contract violation
- treat *_fixture(s).rs as test paths in is_test_path
- fix(agent-task): reclaim provider verification scratch
- Fix agent-task promotion recovery state

## [0.286.7] - 2026-07-15

### Changed
- extract observation bundle serialization into core service
- extract run-evidence persistence into core service
- Model reusable deploy payload preparation
- drop lab handoff dependency on core::artifacts
- extract result-envelope persistence into core service
- delegate loop-sync persistence to core service
- Harden snapshot Git provenance verification

### Fixed
- prevent scheduler retry and scratch-state hangs

## [0.286.6] - 2026-07-15

### Changed
- relocate lab routing from command_contract to commands
- Make daemon operation locks crash-safe
- give spec.rs a commands-free ops_command_spec macro
- retain release artifacts with leases
- use reverse-tunnel session for disconnect session-file cleanup test
- Backfill canonical executor evidence for terminal runs
- skip giant-binary hashing in the shared home guard
- Retain and clean agent-task scratch safely
- relocate safety_manifest from command_contract into cli_surface
- Preserve promoted baselines across cook gate retries
- Persist runner child identity for daemon recovery
- Preserve provider model through Lab publication
- serialize agent_task_batch env isolation via the global home guard
- Add explicit provider candidate adoption

### Fixed
- verify synthetic snapshot git baselines
- restore Lab-flag help scoping to portable commands only
- mark internal workspace crates publish = false
- materialize nested publication artifacts relative to the manifest source

## [0.286.5] - 2026-07-15

### Fixed
- make Lab agent-task recovery durable
- validate publishable workspace manifests
- make Lab contract computation resilient to unresolvable component context

## [0.286.4] - 2026-07-15

### Changed
- relocate output routing from command_contract to commands
- Release agent-task scratch after evidence harvest
- move apply_lab_contract_to_descriptor into the output type layer
- Accept canonical executor evidence during cook publication

### Fixed
- report real homeboy version in rig-schema error + refresh stale fanout assertions
- protect active daemon jobs during reconnect

## [0.286.3] - 2026-07-15

### Changed
- split command_contract output routing from output type definitions
- Complete the Lab agent-task control plane
- split command_contract lab routing out of lab type definitions

### Fixed
- remove duplicate legacy Lab routing
- canonicalize same-family workload command labels (#7972)
- remove duplicate lab routing and Placement impls breaking main build
- unblock reverse-broker mock daemon and restore lease-id validation

## [0.286.2] - 2026-07-15

### Changed
- Allocate run-scoped agent-task scratch
- Make PID-less daemon orphan recovery exact and observable
- Support committed harvest from Lab snapshots

### Fixed
- verify artifact identity on Windows

## [0.286.1] - 2026-07-15

### Changed
- repair stale runner exec/handoff/dispatch assertions
- extract path resolution into homeboy-paths crate
- invert runner CLI parsing via resolver hooks
- Close promotion provider scripts before execution
- update stale-daemon refresh_command assertion for version-pinned refresh
- Confirm exact untracked orphan jobs
- Use configured worktree providers for cook promotion
- extract shared Placement into homeboy-cli-contract crate
- Preserve lazy promotion and provider failure evidence
- Add coherent release-set deploy preflight

### Fixed
- peel refresh refs to commit identity
- repair trace-variant rig fixture, store migration count, and Lab runtime-path preflight

## [0.286.0] - 2026-07-15

### Added
- unify agent task execution budgets
- scope Lab execution placement flags
- persist daemon termination evidence
- coordinate declared agent-task resources

### Changed
- align stale assertions with current service/bench/daemon contracts
- Persist runner child identity for orphan recovery
- move shared resource-policy context into core
- Use configured worktree providers for cook promotion
- Improve fuzz Lab ergonomics
- Persist deploy timing and resumable target state
- Reuse the release artifact during deployment
- Version portable snapshot content identity
- Ignore runner metadata in snapshot identity
- repair stale git-sync and rig-lint conflict fixtures
- Generate PR bodies from typed review dossiers
- break paths<->defaults dependency cycle via resolver hook
- add hermetic Homeboy test context
- extract process and finding types into dedicated crates

### Fixed
- scope harvest provenance to snapshots
- Fix Lab cook harvest path provenance
- guard stale and downgrade deployments
- Fix Git Lab harvest provenance validation
- build release packages once
- verify and reuse release deploy assets
- repair broken test-target build from merge collisions
- Fix explicit Lab runner resource preflight
- remap Lab cook attempt plan paths
- correct artifact size sort and lab-runner default eligibility
- preserve Lab cook provider policy
- report live Lab cook progress accurately

## [0.285.2] - 2026-07-14

### Changed
- format engine primitive re-export
- extract output aggregation types into homeboy-output crate
- extract product identity literals into homeboy-product-identity crate
- Prepare Lab snapshots for committed harvest
- extract engine execution primitives into homeboy-engine-primitives crate
- extract error types into internal homeboy-error crate
- isolate exact-ref hydration fixtures
- extract redaction into internal homeboy-redaction crate

### Fixed
- Fix detached agent task handoff timeout
- bundle retry workspaces before runner clone
- Fix Lab cook artifact promotion and retrieval
- don't offer local bypass as primary rerun to non-interactive agents (#6384)

## [0.285.1] - 2026-07-14

### Changed
- drop redundant native-tls stack from reqwest

### Fixed
- separate deploy health from source freshness

## [0.285.0] - 2026-07-14

### Added
- add typed review dossiers

### Changed
- source version-guard language tokens from extension defaults (#6759)
- make extension script tests noexec-tmp portable and race-free (#6760)
- Harden agent-task plan files and redaction

### Fixed
- hydrate exact-ref deploy worktrees
- preserve promotion provider requests
- recover linked agent-task results after daemon loss
- preserve local agent artifact sizes
- materialize changed-since base without runner origin access

## [0.284.8] - 2026-07-14

### Changed
- split status command god file into focused modules (#7551)

### Fixed
- Fix private Git workspace materialization fallback
- align bench/build diagnostic assertions with actionable contract (#7975)
- enforce embedded docs list/resolve contract (#7607)

## [0.284.7] - 2026-07-14

### Changed
- Propagate Lab workspace verification metadata

### Fixed
- mark local runner execs as placement-resolved (#8115)
- Fix terminal child reconciliation during lease adoption
- materialize retry git baselines
- carry Lab promotion patch content
- persist Lab cook attempt plan before handoff
- Fix cook retry workspace isolation

## [0.284.6] - 2026-07-14

### Fixed
- materialize retry primary checkout on Lab
- preserve live child jobs during lease recovery
- isolate provider rotation attempt worktrees

## [0.284.5] - 2026-07-14

### Changed
- Verify canonical Lab workspace provenance

### Fixed
- recover corrupt runner lease metadata

## [0.284.4] - 2026-07-14

### Changed
- Follow up exact state-loss recovery crash-window fixes
- Reattach live stale runner daemons

### Fixed
- attribute lease-less daemon processes (#8079)

## [0.284.3] - 2026-07-14

### Changed
- prove controller-owned Lab retry handoff
- remove release auto-refactor
- Accept canonical clean refresh identities
- Preserve bounded DOM box evidence

### Fixed
- preserve task workspace for Lab retries
- negotiate remote leaseless recovery contract
- Fix exact lease recovery after daemon state loss

## [0.284.2] - 2026-07-14

### Changed
- Refresh disconnected SSH runners

### Fixed
- derive leaseless recovery intent from subcommand
- omit redundant leaseless recovery selector

## [0.284.1] - 2026-07-14

### Changed
- remove dormant field pattern audit detector
- consolidate passive capture behind trace
- Recover lease-less runner job stores
- Pin controller runtime across dispatch and recovery

### Fixed
- recover mixed historical daemon leases (#8054)
- canonicalize activity lifecycle records
- reattach matching live runner daemon

## [0.284.0] - 2026-07-13

### Added
- enforce terminal run artifact retention
- resolve external worktrees by handle

### Changed
- Recover stale linked rigs from active checkout paths
- Recover lease-less orphan daemon job stores
- Recover missing daemon lease state
- Recover jobs owned by dead runner daemons
- verify committed harvest patch contents
- Unify resource-aware execution placement
- Protect active runner jobs during reconnect
- Preserve runner jobs across reconnects
- Persist Lab cooks before materialization
- exercise committed harvest metadata failure
- Prevent recursive Lab handoffs
- Add controller scratch cleanup lifecycle
- Persist cook phases before Lab dispatch
- format release workflow policy assertion

### Fixed
- Fix Lab cook lifecycle identity staging
- recover dead pre-schema daemon leases
- expose dead lease recovery evidence
- expose orphan lease recovery diagnostics
- resume timed-out draft release uploads
- Fix runtime binary promotion races
- preserve staged cook lifecycle identity (#8009)
- require explicit dead daemon recovery
- adopt proven dead runner daemon leases
- bound observation storage and triage latency
- align extension dev-run workspace dispatch
- check out release quality policy source
- constrain portable promotion handback (#7986)
- recover dead daemon leases with active jobs
- install source upgrades from Cargo target dir (#7995)
- reuse terminal child run evidence
- materialize portable promotion targets as git worktrees (#7986)
- emit visual artifact fixture for selected scenarios
- bind detached Lab cook staging to attempt lifecycle
- keep extension dev runs out of nested Lab dispatch
- pipe portable promotion provider requests (#7974)
- unify detached Lab cook lifecycle identity
- Fix runner-side cook routing boundary
- preserve agent task plans across Lab handoffs
- canonicalize runner workload command identity
- offload agent-task promotion to Lab
- resume controller proxies on recorded runner (#7960)
- repair promisor commit graph bundle closure
- restore review test checkout
- quarantine timed-out workspaces
- promote detached Lab cooks
- recover runner transport agent-task proxies
- atomically persist terminal agent task state (#7939)
- bound project deploy execution phases
- keep daemon jobs in runner namespace
- persist terminal runner poll failures
- isolate committed task harvest
- hydrate promisor objects before Lab bundles
- bind runner child reconciliation identity
- Fix private Lab workspace materialization
- harvest executor committed patches
- preserve exact worktree provider diagnostics
- reconcile disconnected runner children (#7919)
- format extension exit-code test
- derive lint result from producer status
- authenticate exact deploy ref resolution
- fetch missing exact deploy refs from remote
- preserve release test failure evidence
- guide recovery for orphaned runner jobs
- ignore deleted extension dev overlays
- register runner rig installs on controller
- bound status remote version probes
- preserve agent task run metadata across Lab offload
- enforce release blocking review commands

## [0.283.1] - 2026-07-13

### Fixed
- preserve explicit source upgrades without upstream
- bound release auto-refactor
- accept explicit source checkouts without upstream
- bound and report source upgrades

## [0.283.0] - 2026-07-13

### Added
- stream structured runner workload progress

### Fixed
- return source workspace preparation result
- persist controller agent-task offload runs
- promote agent-committed cook changes
- preserve refresh build failure evidence

## [0.282.1] - 2026-07-13

### Changed
- consolidate runner workspace projection
- plan Lab path materialization

### Fixed
- preserve main workspace staging flow
- reconcile detached agent-task liveness
- preserve local source identity for runner upgrades

## [0.282.0] - 2026-07-12

### Added
- rig lifecycle cleanup ownership contract
- deploy components from an exact Git ref
- use extension notification transports
- persist run notification routes
- add unified check command

### Changed
- remove duplicate Lab portability projection
- consolidate Lab dispatch projection
- centralize ops command registrations
- Return detached retries after durable handoff
- consolidate Lab extension injection
- consolidate agent task gate statuses
- Use active load for runner RSS guarding
- consolidate Lab path input discovery
- consolidate Lab workload arguments
- consolidate workload component selection
- consolidate rig extension requirements
- consolidate provider resolution
- Make runner RSS guard capacity-aware
- consolidate rig workspace resolution
- retire string provider command fallback
- consolidate activity lifecycle status
- remove legacy bench helper installation
- stabilize runner status remediation assertions
- remove filesystem trait
- consolidate persisted run label matching
- share git component path arguments
- consolidate output envelope projection
- consolidate command output envelopes
- share remote root normalization
- consolidate output presentation
- update dependency plan invocation assertion
- consolidate output dispatch
- derive command consumers from registry
- reuse core path helpers
- Consolidate test fixture setup
- consolidate contract validation adapters
- consolidate typed JSON file readers
- Consolidate atomic JSON persistence
- consolidate artifact ref projections
- simplify command safety metadata
- centralize configuration command safety
- centralize command registry routing
- Remove dead code and dedupe artifact path validation
- Avoid repeated inventory scans in file path resolution
- Reconcile detached runner terminal state
- Centralize review quality routing
- Revert "Merge pull request #7754 from Extra-Chill/feat/unified-check-entrypoint"
- Use full source revision for runner extension refresh
- Propagate runner extension refresh source ref
- Apply rustfmt
- Move source sync excludes to declared policy
- Make runner doctor tool probes manifest-declared
- Replace staged plugin reconciliation with runtime preflights
- Improve fanout batch partial recovery
- Add explicit extension capability ownership
- Consolidate heavyweight integration tests
- Project daemon job run refs in activity
- Delete legacy absence tests
- Consolidate digest shape tests
- Remove rustc-proven dead code
- Keep fuzz doctor lab contract under audit threshold
- Propagate selected runner Homeboy binary
- Support Lab routing for fuzz doctor
- Stabilize PR fleet landing workflow
- Clarify hot command runner evidence
- Prefer installed extension revision over stale dev overlay
- Verify source upgrade installs built binary
- Warn on same-version source binary drift
- Make runner doctor remediation actionable
- Resolve lab runner alias ergonomically
- Make rig lease resource conflicts actionable
- Annotate landing PRs with local worktrees
- Guard rig source management from lab-only execution
- Guard Lab runner path surfaces
- Surface active runner jobs in remote runs list
- Mark invalid DOM CSS diagnostics
- Improve artifact origin evidence summaries
- Improve runs artifact listing commands
- Document PR fleet holding workflow
- Route adapter execution dispatch
- Make specialist cleanup paths canonical
- Route extension show to Lab runners
- Route adapter JSON dispatch
- Centralize cleanup inventory metadata
- Project path materialization remaps
- Track executor evidence in run resources
- Consolidate adapter output descriptors
- Remove dead Lab contract scaffolding
- Support rig fuzz profiles
- Use scoped changelog notes for component releases
- Accept runner flag for artifact fetches
- Improve package preflight diagnostics
- Validate release package runtime completeness
- Materialize repo root for package preflight
- Persist artifact public access metadata
- Refuse local destructive fuzz by default
- Hydrate release dependencies before quality gates

### Fixed
- export deps execution context helper
- export Lab deps capability helper
- retain completed offload evidence
- preserve daemon job identity across handoff
- skip unavailable Lab deps providers
- package exact refs from verified source
- skip unavailable dependency hydration providers
- declare static lint package policy
- preserve changed lint paths in Lab
- resolve configured hydration assets on runners
- split runner extension parity phases
- consume declarative dependency adapters
- align docs command surface
- hand off runner-local artifact roots
- prefer Lab remediation for resource policy
- repair dead legacy daemon lease
- resolve hydration entrypoints on runner
- reconcile stale runner child runs
- preserve provider policy across Lab offload
- map configured worktree provider results
- Fix dev overlay content parity
- rotate stalled agent-task providers
- resolve provider-managed cook targets
- Fix Lab offload observation lifecycle
- normalize directory deploy permissions
- resolve remote provider probes locally
- route agent-task cook to Lab
- run executor resolution through runner doctor
- block cook when executor require graph is unresolved on disk
- Fix runner extension refresh source revision metadata
- Fix runner dev overlay metadata reconciliation
- Fix rig spec contract linting
- Fix dirty runner dev overlay parity
- Fix runner extension refresh source sync
- Fix daemon exec path materialization metadata
- Fix runner dev overlay extension linking
- Fix runner dev overlay metadata replacement
- Fix release dependency hydration skip
- Fix bench rig wrapper diagnostics
- Fix extension-only dev-sync binary selection
- Fix source upgrade active binary replacement
- Fix extension-only runner dev-sync
- Fix rig fuzz lab extension resolution
- Fix bench scenario path dedupe
- Fix artifact CSS capture diagnostics
- Fix fuzz component script UX

## [0.281.20] - 2026-07-06

### Changed
- Pass release package source path to extensions

## [0.281.19] - 2026-07-06

### Changed
- Support extension deps install plans

## [0.281.18] - 2026-07-06

### Changed
- Hydrate dependencies for Lab workspace offloads

### Fixed
- Fix rig lint conflict marker false positives

## [0.281.17] - 2026-07-06

### Changed
- Clarify runner version alignment remediation
- Stage declared rig path inputs for Lab offload
- Simplify runner exec option construction
- Consolidate command safety descriptors
- Unify command output run rendering
- Consolidate component override schema

### Fixed
- Fix component inventory repair tests

## [0.281.16] - 2026-07-06

### Changed
- Consolidate error cause handling

## [0.281.15] - 2026-07-06

### Changed
- Recover releases from dangling latest tags

## [0.281.14] - 2026-07-06

### Changed
- Clarify review format gate failures

### Fixed
- Fix release recovery for orphaned tags

## [0.281.13] - 2026-07-06

### Changed
- Use typed agent-task lifecycle handoff
- Unify Lab workload metadata derivation
- Unify review lint scope routing

## [0.281.12] - 2026-07-05

### Fixed
- Fix review test formatting gate

## [0.281.11] - 2026-07-05

### Changed
- Honor rig accepted settings during Lab offload
- Bound agent-task provider execution

## [0.281.10] - 2026-07-05

### Fixed
- Fix review quality Lab workload labels

## [0.281.9] - 2026-07-05

### Changed
- Allow executable readiness without env

## [0.281.8] - 2026-07-05

### Fixed
- Fix release workflow hyphenated output references
- Fix release recovery quality gate bypass

## [0.281.7] - 2026-07-05

### Changed
- Guard release package artifacts with skip publish

### Fixed
- recover prepared release tags

## [0.281.6] - 2026-07-05

### Changed
- Collapse quality gates under review

## [0.281.5] - 2026-07-04

### Changed
- Normalize test failures sidecar parsing

## [0.281.4] - 2026-07-04

### Changed
- Deduplicate core helper implementations
- Remove shared asset fallback
- Attach broker tokens to runner daemon requests
- Collapse evidence command satellites

### Fixed
- Fix runner daemon version envelope parsing

## [0.281.3] - 2026-07-04

### Changed
- Speed up git-backed status tests
- Install broker credentials during runner pairing
- Collapse API and release command pillars
- Unify runner extension materialization
- Unify resident lab dispatch tail
- assert serde detail in malformed provider-config error
- Content-edit repo-config dotfiles and prune emptied dirs after rename moves (#7566)
- Derive Title-Kebab-Case rename variants (#7567)
- Complete actionable command envelope loop
- Purge core genericity hardcodes
- Derive Title_Snake_Case rename variants (#7556)

### Fixed
- Fix remote daemon handshake noise parsing
- Fix remaining release blockers from #7529

## [0.281.2] - 2026-07-04

### Changed
- Unify Lab path materialization context
- Unify daemon freshness repair policy

### Fixed
- Fix rename path-move integrity: move skipped-content files and preserve nested path segments (#7555)
- Fix explicit --variant mappings losing to auto-derived variants with same from (#7553)

## [0.281.1] - 2026-07-04

### Changed
- Unify cleanup front door
- Add rig extends array merge directives
- Add typed agent-task workload contract
- Add core compatibility constraints to extension manifests
- Tokenize daemon lifecycle leases
- Unify daemon exec HTTP transport

## [0.281.0] - 2026-07-04

### Added
- add disposable local db runtime helper
- add v2 command result envelope
- unify daemon lifecycle lease
- model runner runtime materialization status
- carry source materialization in lab route plans
- index detached runner handoffs
- harden resource lifecycle cleanup index
- resolve agent-task prompt store references
- load test settings from json files

### Changed
- Purge legacy test debt
- Add typed actionable command envelopes
- Add runner dev-sync extension overlays
- Prune extension manifest contract metadata
- delete tombstone, absence, and shape-matrix tests
- Add unified activity surface
- Add transport-neutral runner file transfer
- Add runner dev-sync binary handoff
- Honor GitHub host proxy env in deploy release-asset downloads
- Keep fanout cook-batch dry-run local
- bound slow rust suite
- consolidate local exec and ssh transfer plumbing
- make dependency tools declarative
- extract provider config preflight
- Add configurable agent-task provider rotation
- remove WordPress assumptions from core fixtures
- Clarify linked extension update repair path
- Gate fuzz mutations on isolated runs
- Add stable workload planning command
- Add dependency adapter manifest boundary
- Add env materialization plan contract
- Route reverse workers through execution envelopes
- Stabilize reverse worker cancellation test
- Normalize remote runner secret plans
- Record rig resources in lifecycle index
- Remove product defaults from core bundle

### Fixed
- restore rust extension binding lost in test-suite bounding
- Fix agent runtime manifest diagnostics
- Fix hanging worker cancellation test
- cover component-prefixed release gate tags
- enforce resource lifecycle ttls
- Fix multi-project deploy component resolution
- preserve agent-task provider exit diagnostics
- isolate agent task executor evidence by run
- clarify cook-batch provider selection
- normalize agent task provider invocations
- compact runner exec output
- expose rig workloads in bench list
- accept json flag on structured commands
- materialize rig settings env for resources
- Fix shared-repo component tag resolution across deploy, changes, and status
- lint only authored rig package files
- resolve run labels in runs readers
- fail bench gates for unrun fixtures
- isolate agent task machine state tests
- refresh runner mirrors before run listing
- preserve runner daemon parse recovery context
- clean terminal runner workspaces
- report detached lab handoff as running
- test homeboy-owned generated build dir instead of blessing bare build/
- detect builtin Rust cleanup artifacts
- preserve fuzz rig context in lab offloads
- lock path materialization contract shape
- preflight agent-task lab secrets
- reconcile ownerless running records
- preserve executor failure telemetry
- persist detached lab agent-task records
- normalize bare-directory local_path to absolute
- normalize project attachment local_path so release and deploy agree (#7410)
- require git checkout for implicit agent-task cwd
- reduce rig portability lint false positives
- scope run artifact listings
- surface orphaned runner child runs
- clarify runner evidence provenance
- reconcile lab mutation output
- preserve rig check stderr success

## [0.280.13] - 2026-07-03

### Fixed
- surface cleanup provider progress
- add status timing diagnostics
- reject packaged source for self cleanup

## [0.280.12] - 2026-07-03

### Changed
- Hydrate dependencies in lab workspace materialization before executor start
- remove legacy and freeze-theater coverage

### Fixed
- require configured Homeboy path for remote runners
- preflight resident lab env paths
- register artifact postprocess command docs
- return status quickly outside registered contexts
- fail closed for controller secrets

## [0.280.11] - 2026-07-03

### Changed
- Add rig lint and stable planning commands
- Discover resource lifecycle records
- Report runner lifecycle outcomes
- Project provider config materialization plans
- Project lab handoffs to runner records
- Expose runtime contract constants
- Materialize secret env handoff contracts

## [0.280.10] - 2026-07-03

### Changed
- Install dependency adapter shared assets

### Fixed
- stop runner daemon on disconnect

## [0.280.9] - 2026-07-03

### Changed
- Split Lab bench dispatch extensions
- materialize Lab secret env plans
- consolidate command registry metadata
- unify cleanup resource intents
- add runner materialization contract
- declare Lab secret env sources

## [0.280.8] - 2026-07-03

### Changed
- Log Lab offload command provenance
- Refactor bench lab offload command planning

## [0.280.7] - 2026-07-02

### Changed
- Keep refreshed extension sources durable
- Remove duplicate CI failure triage command
- Add secret env materialized handoff contract
- Refactor fuzz workload file staging contract
- Record extension dev-run overlay lifecycle
- consolidate core boundary policy guard
- Remove changelog self flag
- remove no-match refactor fixture
- Preserve typed test settings
- Recognize metadata-only extension revisions
- Persist linked extension source metadata
- Materialize extension sources for Lab refresh

### Fixed
- Fix extension dev-run shared asset sync
- Fix bench lab env provider extension forwarding

## [0.280.6] - 2026-07-02

### Changed
- Normalize runner terminal outcomes
- Add artifact postprocess runner command
- Expose runner workspace lifecycle metadata
- Record extension dev-run runner outcomes
- Add all-package rig lint contract
- Export artifact contract constants
- Carry runner secret requirements as plans
- Use generic dependency path handoff
- Forward rig extensions in Lab bench offload

### Fixed
- Fix lab bench rig extension propagation
- dedupe generated changelog entries
- allow default-head worktree releases
- Fix extension dev-run workload secrets initializer

## [0.280.5] - 2026-07-02

### Changed
- Add runner resource guardrails
- Accept mapped extension settings in runner parity
- Recover stale runner job output
- Classify runner daemon polling disconnects
- Keep refreshed runner Homeboy on PATH
- Materialize extension sources for Lab refresh
- Make worktree artifact cleanup explicit

### Fixed
- Fix Lab runner-hosted bench routing
- Fix bench rig extension selection

## [0.280.4] - 2026-07-02

### Changed
- Use generic lab capability requirements
- Record runner workspace materialization plans
- Preserve secret env plans through runner execution
- Normalize runner refresh-plan execution output
- Remove stale CLI compatibility surfaces
- Accept dotted extension object settings
- Improve task worktree cleanup reporting
- Report artifact cleanup hotspots
- Handle missing task worktree sources
- Support component execution environment config
- Use resource lifecycle for workspace cleanup
- Export runtime artifact contract constants
- Add secret env plan materialization contract

## [0.280.3] - 2026-07-02

### Changed
- Send runner snapshot to daemon exec jobs
- Prefer configured runner homeboy path in job env
- Add runner execution contract projections
- Consolidate resource lifecycle cleanup primitives

## [0.280.2] - 2026-07-02

### Changed
- Verify source upgrade replacement target
- Add runner orchestration provenance
- Add extension dev-run runner workflow
- Add runner extension health diagnostics
- Clarify controller extension metadata errors
- Preflight runner extension settings

### Fixed
- realign stale source-build runner paths

## [0.280.1] - 2026-07-02

### Changed
- Add rig host mutation pipeline step
- Use workspace materializer for dependency cache commands
- Add lifecycle resource cleanup planning
- Add fuzz campaign execution dispatch
- Add host mutation lifecycle contract
- Add run outcome envelope contract
- Wire lifecycle records for promoted artifacts
- Add runs resource inspection CLI
- Use workspace materializer for direct git sync

## [0.280.0] - 2026-07-02

### Added
- expose bench passthrough args env

### Changed
- Add fuzz campaign planner
- Add resource lifecycle index contract
- Add workspace materializer primitive
- share dependency provider command runner
- Add structured runner handoff evidence
- Add structured PR finalization outcome contract

## [0.279.1] - 2026-07-02

### Fixed
- skip source pull on detached upgrades
- resolve nested lab fuzz replay cases
- prepare source upgrades from worktrees
- accept forced same-version upgrades

## [0.279.0] - 2026-07-02

### Added
- add logs evidence metadata

### Changed
- Clarify dependency provider boundary
- neutralize rig spec fixtures

### Fixed
- thread lab source path remaps
- clarify fuzz replay dry-run contract
- guide lab fuzz directory artifacts
- remap lab passthrough source paths
- gate mutating file commands behind apply
- wire runner exec secret env contract
- register non-core command docs
- surface stale runtime env overrides
- explain stale source upgrade swaps
- handle detached runner source refresh
- guide lab version drift recovery

## [0.278.1] - 2026-07-01

### Fixed
- persist lab fanout handoff status
- add lab contract for worktree cleanup
- surface runner workspace prune bytes
- propagate forced worktree cleanup removal

## [0.278.0] - 2026-07-01

### Added
- sync local runtime sources for Lab refresh

### Fixed
- clarify agent-task provider work status
- give cook attempts unique run ids

## [0.277.0] - 2026-07-01

### Added
- enforce rig runner tool capabilities

### Changed
- Promote committed agent-task changes

## [0.276.1] - 2026-07-01

### Fixed
- preflight release runner disk space
- resolve lab fuzz replay artifacts
- stage nested codebox workload json files

## [0.276.0] - 2026-07-01

### Added
- scope rig bench checks by scenario
- register artifact postprocess contract

### Changed
- cover rig check lab path offload

### Fixed
- prepare rig dependencies before bench checks
- clarify rig up lab remediation
- stage codebox fuzz workload files
- keep cook agents out of git finalization
- keep agent-task finalization on controller

## [0.275.0] - 2026-06-30

### Added
- export contract constants
- add contract validation CLI
- add contract normalize command
- add contract registry CLI

### Fixed
- Fix rig run Lab workload label

## [0.274.0] - 2026-06-30

### Added
- export homeboy contract schemas

### Changed
- Define agent runtime contract handshake
- Add extension contract producer manifest surface
- Add rig run bench primitive

## [0.273.3] - 2026-06-30

### Changed
- Deduplicate conventional rig bench workloads

## [0.273.2] - 2026-06-30

### Changed
- Forward Lab rig checkout root env

## [0.273.1] - 2026-06-30

### Fixed
- Fix runner exec script-file env handling

## [0.273.0] - 2026-06-30

### Added
- add run lifecycle status contract
- add secret env source mapping primitive
- add extension materialization source contract
- add resource cleanup intent contract
- expose fuzz workload validation
- validate reviewer-facing artifact refs
- add resolved agent runtime execution contract
- add generic loop lifecycle schemas

### Changed
- Add artifact manifest path helpers
- add run location index

## [0.272.2] - 2026-06-30

### Changed
- Validate dependency materialization env prefixes

## [0.272.1] - 2026-06-30

### Changed
- neutralize generic extension fixtures
- remove obsolete legacy flag rejection tests
- Test plugin subpath dependency materialization before fuzz prepare

### Fixed
- treat empty cook patches as no changes

## [0.272.0] - 2026-06-30

### Added
- add generic worktree cleanup providers

### Changed
- remove legacy component create flags
- centralize runner materialization contracts
- align release blockers with current contracts

### Fixed
- allow empty patch artifacts
- pass fanout worktree to provider dispatch
- materialize rig dependencies before fuzz prepare
- centralize release package scope
- ignore unrelated runner secret env
- require CI release evidence for tag-only releases
- run lint autofix after semantic lint refactors
- point stale local runner diagnostics at upgrade
- clarify agent task provider identity
- drop undeclared inherited secret env
- preserve monorepo package paths in worktrees
- keep runtime replay summaries provider-owned
- resolve lab worktree source checkout
- Fix fanout worktree creation without DMC
- preflight recipe command compatibility

## [0.271.0] - 2026-06-30

### Added
- add generic performance hotspot summary contract
- add artifact postprocess runner contract
- add generic runner capability plumbing
- add rig dependency materialization contract

### Changed
- Surface Codebox replay context

### Fixed
- route fanout cook-batch lab label
- resolve runner capability error collision
- add runner dependency cache primitives
- tighten lab handoff artifact manifest contract
- stabilize agent-task fanout artifact manifest
- validate runner secret env inheritance
- add agent task publication intent contract
- structure dependency lifecycle failures
- prepare fuzz list rig dependencies
- add runtime package refresh command
- reduce runner-resident read polling noise
- emit runner job heartbeat progress
- guide offloaded agent-task status reads

## [0.270.4] - 2026-06-30

### Fixed
- use primary checkout for lab fuzz rig paths
- allow replay dry-run artifact refs without context

## [0.270.3] - 2026-06-30

### Fixed
- resolve rig fuzz paths for lab replay
- label extension refresh lab offloads
- materialize rig component paths for fuzz lab runs

## [0.270.2] - 2026-06-30

### Fixed
- allow pruneable provider plugin paths in lab preflight

## [0.270.1] - 2026-06-29

### Fixed
- clarify blocked controller status
- add controller reconcile-stale flag

## [0.270.0] - 2026-06-29

### Added
- add `runs watch` live watcher + daemon completion notifier

### Changed
- Report relative fuzz hotspot convergence
- Add generic fuzz hotspot dimensions
- Translate rig-install source path on --runner offload
- Detect stale runner-side component builds (runtime overlays)
- Add fuzz sequence plan handoff
- Improve fuzz evidence replay portability
- Relax destructive fuzz isolation proof reset requirements
- add -q/--field JSONPath selector and harden artifact get --output
- Add generic dependency-aware release cascade (--cascade)
- Normalize component local_path to absolute on set and reconcile
- Add compact runs proof signal surface (#6945)
- Stop duplicating stdout in runner job logs; add compact/tail modes
- Surface the failing command and output for release preflight.test
- Add fuzz minimize and portable bundle bytes
- Enforce explicit isolation proof for destructive fuzz
- Add generic fuzz exploration contracts

### Fixed
- Fix fuzz run action policy parity

## [0.269.4] - 2026-06-29

### Changed
- Lab offload: don't hard-block a connected under-capacity runner on a transient active-jobs poll miss

## [0.269.3] - 2026-06-28

### Changed
- Absolutize --path override so component root is always absolute

### Fixed
- keep workspace metadata out of git status
- harden workspace prune scan quoting

## [0.269.2] - 2026-06-28

### Fixed
- block lab sync under disk pressure

## [0.269.1] - 2026-06-28

### Changed
- harness audits via run_main_audit_workflow (CI entry point) to close fidelity gap
- enrich harness fixture for test-path skip + agnostic detector coverage

### Fixed
- bind canonical typed artifacts
- fetch tags before reachability guard; fix batch rollup

## [0.269.0] - 2026-06-28

### Added
- opt-in remote cancel on controller wait-timeout
- add chaos fuzz sequence contracts
- allow isolated destructive campaigns

### Changed
- runtime audit regression harness on fixture tree (#6855 enabler)
- make stuck rig locks reclaimable + surface holder details (refs #6891)

### Fixed
- verify destructive isolation
- validate lab source snapshot handoff
- fix(agent-task): inspect provider boundary inputs
- fix(agent-task): surface child failure signatures

## [0.268.0] - 2026-06-28

### Added
- per-group exempt_when_line_matches for thin_command_adapter (skip delegation false positives)
- add ignore_line_matches to thin_command_adapter (skip fn-decl false positives)
- report explicit build provenance on every deploy

### Fixed
- surface symlink->real-dir target swaps on archive install

## [0.267.1] - 2026-06-28

### Fixed
- hydrate remote matrix packets and accept run labels

## [0.267.0] - 2026-06-28

### Added
- add lint-only entry point and array-merge mode for extends
- add core emit-lint-finding and emit-test-failure shims

### Changed
- Document composable workload evidence contract
- extract observe process-probing + trace-result writes to core
- move gh-actions artifact/cache fs writes to core
- move loop-inventory run persistence to core/observation
- inject core's resolved changed-file list into runners
- Surface generic DB query fuzz hotspots
- move settings-matrix parent-run persistence to core
- move observed-workflow abstraction from command layer to core/observation
- make four recurring local test reds deterministic
- Consolidate vestigial CLI top-levels: lab→runner, doctor→self

### Fixed
- fix(code-audit): grammar-drive the four starved fingerprint fields
- tolerate compatible (same-minor) controller/runner version drift

## [0.266.3] - 2026-06-27

### Changed
- extract trace observation persistence to core/observation/lifecycle
- move trace-experiment-bundle fs writes from command layer to core/trace_experiment
- move trace-matrix fs writes from command layer to core/trace_compare
- make six recurring local test reds deterministic
- move compare-variant fs writes from command layer to core/trace_compare

## [0.266.2] - 2026-06-27

### Changed
- move compare-bundle fs writes from command layer to core/trace_compare
- refactor(git,release): unify CI-check classification and advanced-remote rebase recovery
- Table-drive code_audit Manual detectors onto descriptor dispatch
- unmask api_jobs dead-code, disambiguate db/deps module names
- move system-memory probing from command layer to core/resources
- refactor(agent_task): add shared From bridges for status enums and a single run-state setter
- move atomic output-file helpers from command layer to core/io
- own runs evidence assembly in evidence_report facade
- Symlink shared monorepo assets for linked extension installs
- clear field_patterns in triage/watch via serde flatten
- code_audit: de-hardcode WP/Automattic literals from core + audit bug fixes
- git/release/deploy: make remote name and GitHub host generic
- reap run-scoped offload workspaces with a MaterializedWorkspace RAII handle

### Fixed
- Fix fuzz run status reconciliation
- keep secret env off SSH argv; drop hardcoded provider tokens; close offload orphan
- resolve compiler warnings (dead code, unused imports, privacy)
- fix(agent-task): correct loop-controller correctness bugs

## [0.266.1] - 2026-06-27

### Changed
- clear field_patterns in git/pr_land via serde flatten
- clear field_patterns in runs/gh_actions via serde flatten
- record path materialization plan
- add durable execution record
- Fail bench runs on rig result gates
- Add fuzz artifact hotspot cohorts
- runs artifacts: add --pull to retrieve artifact bytes locally
- warn loudly when a runner stays version-degraded
- clear field_patterns via serde flatten (batch 6)

### Fixed
- clear error when rig spec uses an unrecognized component schema

## [0.266.0] - 2026-06-27

### Added
- sync runner exec workspace snapshots

### Changed
- clear field_patterns (batch 5)
- Preserve bench child command failures
- Support adopted workspace refs
- extract shared serde fields via flatten (field_patterns batch 4)
- Add generic fuzz sampling contract

### Fixed
- label runner artifact path scope

## [0.265.2] - 2026-06-27

### Changed
- prune stale field_patterns baseline row (batch 3)
- extract shared cleanup size totals via serde flatten (field_patterns)
- extract shared fields via serde flatten (field_patterns)
- Clean product terms from generic runtime boundaries
- Make fuzz measurement profile non-blocking

### Fixed
- complete #6705 runtime->tool rename cleanup (unbreak main test build)

## [0.265.1] - 2026-06-27

### Changed
- Stabilize Lab path remapping and daemon reads
- Support lab workspace refs in path settings
- Report lab Homeboy binary provenance
- Add lab refresh workspace mapping contract

### Fixed
- Fix rig-owned bench setting warnings
- Fix lab envelope workspace metadata

## [0.265.0] - 2026-06-27

### Added
- surface extension iteration diagnostics

### Changed
- Add generic agent-task contract fixtures
- Expose runner envelope in lab refresh handoff
- extract shared controller args into flattened sub-struct (field_patterns)
- group infra modules into runtime/ to clear DirectorySprawl
- Clean up stale command contract tests
- Add lab runner execution envelope output
- Surface generic runtime diagnostics
- extract test modules from core_fingerprint + field_patterns to clear GodFiles
- Add typed fuzz evidence refs
- extract conventions test module into tests.rs to clear GodFile
- Add generic artifact postprocess runner
- Add fuzz observation hotspot ranker
- Add runner execution envelope foundation
- Persist fuzz result envelopes from runs
- Add fuzz run tracker refs
- Hydrate controller workflow artifact inputs
- Support controller dynamic artifact fanout

### Fixed
- clarify daemon versus job binary versions
- recover fuzz artifacts after stdout truncation
- include extension env in runner contract

## [0.264.2] - 2026-06-27

### Changed
- Add runs dossier command
- Decouple runtime diagnostics from WP Codebox status
- Add typed lab refresh handoff plan
- Add runner workspace snapshot discovery
- Add Lab refresh planning command
- Add runner workspace pull recovery
- Clarify runner workflow binary status
- Add runner exec artifact dir promotion

## [0.264.1] - 2026-06-27

### Changed
- split observation/store god-file into module dir
- split component/inventory god-file into module dir
- split triage tests.rs god-file into tests/ subdir
- split controller_service tests.rs god-file into tests/ subdir
- Hydrate runner artifacts from runs commands
- Improve cleanup artifacts operator summary
- Report cleanup artifact session totals
- Improve cleanup artifacts non-git error
- Clarify runner Homeboy binary roles
- Preserve rig package source metadata
- Recover Lab results after stream truncation
- Surface runner exec structured summaries
- Fail bench matrix on declared result gates
- Remove deprecated bench reader aliases
- Propagate run ids to claimed runner jobs
- Classify extension action safety
- Persist bench URL artifacts from run files
- Fail closed on materialized runtime ref readiness

### Fixed
- retry transient artifact directory cleanup
- Fix controller fork run isolation

## [0.264.0] - 2026-06-27

### Added
- feat(agent-task): add issue cook batch fanout
- feat(agent-task): stamp canonical fanout ownership

### Changed
- Improve controller failure diagnostics
- split bench tests.rs god-file into tests/ subdir
- Validate command workflow runtime kind
- Support rig workload env providers
- Allow rig dependencies in Lab materialized sources
- Support rig package dependencies
- Apply controller cwd defaults to command workflows
- Recognize canonical fuzz result envelopes
- Prefer local rig package for bench runs
- Block Lab offload on runner version drift
- Preflight Lab secret env handoff
- Surface agent task lifecycle events in runs evidence
- Clarify Lab failure context contract fields
- Allow single-cell bench matrix runs
- Support rig check path override
- Install agent task contracts with extension assets
- Add Lab runner availability preflight
- Add typed agent-task runner lifecycle events
- Add runner availability diagnostics
- Add runs env provenance output
- Decouple artifact browser capture providers
- Declare runner workload followups
- Make Composer installs deterministic
- Add trace profile compare bundle metadata
- Move top-level safety metadata into CommandSpec
- Add runner handoff identity contract
- Add typed lab secret env handoff entries
- Add agent-task evidence hydration command
- Surface controller child failure diagnostics
- Move Lab support summaries into CommandSpec
- Add agent-task diagnose evidence hydration
- Auto-offload controller materialization to Lab
- Support registry-backed rig components
- Add Lab env provenance metadata
- Add typed runner handoff envelope
- Add runner diagnostic declarations
- Consolidate command spec descriptor routing
- Add static artifact DOM box capture
- Add static artifact capture command
- Add Lab runner file transfer abstraction
- gate high-risk safety manifest metadata
- Make PR checks direct and actionable
- Detect stale runner runtime paths
- Report WP Codebox runtime selection
- Add typed runner lifecycle metadata
- apply rustfmt to rig test
- refactor(command-contract): centralize top-level command specs
- Route rig sync source management to runner
- Strip Lab routing flags from runner rig install
- Translate runner rig source package paths
- Parse runner refresh identity JSON payload
- Allow owned stack refresh during rig reinstall

### Fixed
- Fix rig install schema compatibility errors
- fix(agent-task): emit valid controller next commands
- bind lab agent-task run ids
- prune orphaned lab workspaces
- fail proofs on expected metric mismatch
- route trace dispatch timeout
- mirror downloaded agent-task output
- support directory exec artifacts
- infer runtime provider secret env
- bound command action execution
- parse refresh identity after command output
- fix(agent-task): initialize cook-batch workspace materialization
- fix(agent-task): materialize fanout runner workspaces
- Fix rig reinstall over stale registry specs
- port from-spec loop primitives

## [0.263.0] - 2026-06-26

### Added
- run artifact postprocess steps

### Changed
- refactor(agent-task): declare provider result contracts
- retry Homeboy test check

### Fixed
- clarify agent-task provider preflight drift
- surface rig package freshness evidence
- return detached lab handoff output
- summarize SSI matrix artifacts
- enforce execution budgets
- add lab homeboy binary refresh
- route lab secret env through plan
- scope matrix artifact summaries to run
- capture offloaded exec artifacts
- preview static artifacts
- attach directory artifacts
- prefer explicit exec run id
- surface PR branch cleanup warnings
- port from-spec loop primitives
- Fix runner option parsing for artifact attach
- plan portable command matrices
- attach exec summary evidence
- fix(agent-task): route fanout run-plan through Lab
- surface runtime evidence refs
- expose runtime bundle budgets
- expose reusable workspaces
- surface artifact capability diagnostics

## [0.262.0] - 2026-06-26

### Added
- persist artifacts and compare runs
- surface static HTML preview entrypoints
- surface generic matrix summaries

### Fixed
- run rig workloads over native scripts
- attach runner-side artifacts
- promote exec artifacts to runs
- scope monorepo changelog commits

## [0.261.0] - 2026-06-25

### Added
- add fuzz runtime doctor

### Changed
- Expose agent task bridge status
- split component/mod.rs god-file into submodules
- split agent_task god-file into module submodules
- split agent_task_promotion god-file into module dir
- split agent_task_service god-file into module dir
- Add report artifact comparison
- Separate matrix quality findings from failures
- split agent_task_lifecycle god-file (tech debt)
- Improve runner exec run naming
- split agent_task_loop_controller god-file into module dir
- Summarize matrix run artifacts

### Fixed
- restore imports in extracted test modules after god-file splits
- prevent concurrent attach-path write races
- allow component removal with stale remaining paths
- scope project local path validation
- skip already-at-head dry runs before preflight

## [0.260.2] - 2026-06-25

### Changed
- extract command-safety-manifest derivation into command_contract (#4255)
- reduce install_test.rs top-level item count under threshold (#6345)

## [0.260.1] - 2026-06-25

### Fixed
- filter local package checks by id before parsing

## [0.260.0] - 2026-06-24

### Added
- check local rig sources
- add job-scoped runner overrides
- add measurement profiles and observations
- capture host-level telemetry for offloaded benchmark runs (#3258)
- structured offload overhead phase timings in run metadata (#3001)
- enrich Lab-cannot-proceed errors with runner/workspace/ref/dependency + fix command (#4336)
- feat(agent-task): one-command controller proof workflow (#6222)
- first-class lab fuzz run/list route (#5790)
- runtime overlay dependency-install contract for offload (#3831)
- materialize declared dependency graph on offload (#3292)
- feat(agent-task): compile loop controller spec into executable plan (#5101)
- reconcile runtime dependency conflicts before dispatch (#6223)
- feat(agent-task): materialize declared runtime dependency graph for Lab proofs (#6121)
- preserve canonical git provenance for materialized component paths (#4314)
- persist extension setup runtime env for Lab fuzz execution (#5919)
- write Lab artifacts outside synced checkout to avoid dirty workspace (#6219)
- mirror raw fuzz results into run evidence (#5997)
- feat(agent-task): reconcile stale controller state on proof runs (#6221)
- feat(agent-task): compact controller failure summary with evidence refs (#6220)
- add hotspot measurement contracts
- report command surface drift
- feat(agent-task): live cancellation of running provider process trees (#5680)
- feat(agent-task): emit durable run id before Lab offload execution (#5684)
- feat(agent-task): make dispatch provider/selector config self-explanatory (#6122)
- snapshot workspaces satisfy git-checkout for write-capable tasks (#6136)
- feat(agent-task): propagate runtime provider/model opts in from-spec (#6125)
- feat(agent-task): guard controller resume against stale loop state (#6123)
- persist generic fuzz run evidence
- feat(agent-task): link latest raw executor input/result as run evidence (#6124)
- add strict artifact gates
- reuse performance hotspot summaries
- surface concurrent main advance before final notes/tag (#6141)
- guard --no-github-release against misuse on manual releases (#6137)
- clarify publish vs GitHub Release terminology (#6139)
- advertise repair command when GitHub Release is missing (#6138)

### Changed
- Surface nested Lab run failure causes
- split oversized tests.rs and types.rs (#6285)
- reduce execution.rs item count under threshold (#6276)
- make offload stream-truncation test non-vacuous (#6265)
- Stabilize fuzz hotspot compare contract
- Add Lab runtime dependency reconciliation diagnostics
- Improve provider secret readiness status
- Support static workflow fanout declarations
- remove Studio CLI path inference
- remove product-specific tool config
- centralize status check config
- remove low-signal output contract scaffolding
- align command adapter migration expectation
- make 4 vacuous tests assert on real production output (#6205)
- split offload.rs god-file (#6189)
- test(agent-task): make loop-compile runtime-opts test non-vacuous (#6197)
- Consume public Codebox result envelopes
- split plan_steps.rs god-file (#6181)
- split oversized mod.rs and types.rs (#6166)
- Skip prior observations in hotspot traversal
- Parse nested fuzz hotspot payloads
- Read remote artifacts in runs hotspots

### Fixed
- realign cli_surface trace manifest + harden process_tree SIGKILL escalation
- restore RED-main tests after merge-volume drift (clusters A/B/C)
- smooth refactor and rig source no-ops
- suppress keyword duplicate warnings
- preserve exact rename variants
- isolate id installs from stale sources
- default rename target to cwd
- pin runner workload extension revisions
- export validation dependency paths
- avoid placeholder contract fields
- sync rig check packages before offload
- keep linked local checks on controller
- keep render operation family generic
- Fix runner daemon exec handoff
- repair remaining failing tests (main RED)
- preserve file-write newlines and require git checkout for run-from-spec routing
- repair 3 upgrade::runners tests (main RED)
- repair 6 dead_guard detector tests (main RED)
- Fix Lab dispatch provider config remapping
- Fix Lab controller dispatch secret handoff
- require git checkout for explicit cook backends
- classify additional command safety metadata
- surface project resolution errors
- type terminal daemon reporting failures
- fix(agent-task): enforce controller runner policy
- validate derived workload secrets
- surface detached handoff run ids
- include subdirectory in component changelog URL (#6146)

## [0.259.0] - 2026-06-23

### Added
- aggregate fuzz hotspots
- discover inventory artifacts

### Changed
- Use neutral runtime fixtures in controller support tests
- Integrate WPSG loop runtime support

## [0.258.0] - 2026-06-23

### Added
- plan execution from target inventory

### Changed
- split evidence.rs god-file into modules
- split fuzz.rs god-file into modules
- split worker.rs god-file into modules

## [0.257.0] - 2026-06-23

### Added
- compare result envelopes
- execute replay commands
- validate canonical case logs

### Fixed
- fail workload invariant counters
- use generic campaign failure status

## [0.256.4] - 2026-06-23

### Fixed
- expose shell-safe setting env vars
- run rig prepare pipeline
- ignore injected force-hot in workload labels

## [0.256.3] - 2026-06-23

### Fixed
- accept configured homeboy executable labels
- apply rig setting overrides before planning

## [0.256.2] - 2026-06-23

### Changed
- split pipeline.rs god-file into modules
- split workspace.rs god-file into modules
- split doctor.rs god-file into modules

## [0.256.1] - 2026-06-23

### Changed
- split workload dispatch validation
- cover lab registry contract consistency

### Fixed
- gate reports on required artifacts
- validate workload result refs
- reject provider config stdin offload
- Fix fuzz Lab sandbox path handling

## [0.256.0] - 2026-06-23

### Added
- add job broker wrappers

### Changed
- extract offload fallback helpers
- split runner.rs god-file into modules
- split execution.rs god-file into modules
- split run.rs god-file into modules
- centralize agent-task spec materialization

### Fixed
- fail invalid provider config specs locally
- fix(agent-task): reject empty dispatch task prompts
- reject workload command drift
- require explicit lab registry metadata
- fix(agent-task): bound controller fanout
- persist result envelopes with runs
- fix(agent-task): bound spec generator execution

## [0.255.11] - 2026-06-23

### Changed
- split github_release.rs god-file into modules
- split run.rs god-file into modules
- split git.rs god-file into modules

### Fixed
- restore runs and release test builds
- forward offloaded output files

## [0.255.10] - 2026-06-23

### Changed
- split runs.rs command god-file
- remove deprecated version target command

### Fixed
- fail invalid provider config secret discovery
- fix(agent-task): bound command gate execution
- fix(agent-task): reject unknown task fields
- validate workload secret handoff

## [0.255.9] - 2026-06-23

### Changed
- Bound controller run-from-spec output
- Add release package recovery command
- remove low-signal helper coverage
- Preserve release artifacts for repair hints
- Expose fuzz sandbox descriptor

### Fixed
- keep recovered artifact durable path
- preserve structured output for noisy offloads
- flag map write mutation
- fail missing coverage evidence
- fix(agent-task): bound controller resume
- fix(agent-task): reject invalid dispatch cwd
- Fix release head tag recovery diagnostics
- Fix GHE release gh environment

## [0.255.8] - 2026-06-23

### Changed
- split observation.rs god-file into modules
- split preview_ingress.rs god-file into modules

### Fixed
- fall back when generated notes are unavailable

## [0.255.7] - 2026-06-23

### Changed
- Support lab extension refresh
- Introduce fuzz gate metrics profile

## [0.255.6] - 2026-06-23

### Changed
- Count metadata fuzz artifacts in gates

### Fixed
- Fix artifact-only fuzz gates

## [0.255.5] - 2026-06-22

### Changed
- split tunnel.rs god-file into modules
- split client.rs god-file into modules

### Fixed
- Fix lab runner source path handling

## [0.255.4] - 2026-06-22

### Changed
- split audit.rs god-file

## [0.255.3] - 2026-06-22

### Changed
- split orchestration.rs god-file into modules

### Fixed
- Fix detached managed source refresh
- fix(agent-task): preserve runtime workflow inputs

## [0.255.2] - 2026-06-22

### Changed
- split api_jobs.rs god-file
- split browser_evidence_compare.rs god-file into modules

### Fixed
- Fix run-from-spec dispatch defaults
- download private GHE release assets via API

## [0.255.1] - 2026-06-22

### Fixed
- use body files for issue markdown
- refresh managed runner sources before fuzz dispatch
- merge PRs without local checkout cleanup
- classify daemon disconnects as recoverable
- refresh stale lab daemon before dispatch
- honor nested result failures

## [0.255.0] - 2026-06-22

### Added
- mirror reverse worker artifact content

### Changed
- split rename/mod.rs god-file into submodules
- split grammar.rs god-file into modules
- split triage.rs god-file into modules
- refactor(code_audit): split mod.rs god-file into submodules
- Prepare detached source checkouts during upgrade
- add deploy config view
- trim stale suite coverage
- Protect remote runner secret env
- Make runs readers canonical for benchmarks
- expose delegated portability contracts
- Expose extension command manifests
- Add runner workload dispatch contract
- split run.rs god-file into modules
- split fuzz.rs command god-file into modules

### Fixed
- report effective WP Codebox binary
- update workload test fixtures
- refresh extensions during parity sync
- route controller run-from-spec
- surface related lab fuzz result artifacts
- preserve raw results on parse failure
- prepare detached runner source checkouts
- fail closed on release asset misses
- route agent-task fanout batches
- fix(agent-task): record pre-execution failures after claim
- use shared target source path resolution
- fail closed for coupled component groups
- redact command displays
- guide lab flag users to runner commands
- include actionable read list failures
- make command registry authoritative
- remap absolute file argv before dispatch

## [0.254.0] - 2026-06-22

### Added
- feat(agent-task): add durable fanout batches
- add bounded controller run from spec

### Changed
- split runners.rs god-file into modules
- style(agent-task): format command surface test
- refactor(agent-task): make cook the one-shot workflow
- Authenticate GitHub release asset downloads
- Export rig context for fuzz workloads
- split execution.rs god-file into modules
- Format agent task command exports
- clean brittle contract coverage

### Fixed
- Fix agent task controller reexports
- align scoped command contract expectations
- fix(agent-task): import cook dispatch dependencies after rebase
- fix(agent-task): resolve cook loop rebase fallout
- fix(agent-task): satisfy cook parse contract in prompt test
- fix(agent-task): keep dispatch internal after cook unification
- Fix fuzz workload run file path

## [0.253.2] - 2026-06-22

### Changed
- refactor(agent-task): make fanout batch cook
- test(agent-task): keep doctor runner route covered

### Fixed
- record queued worktrees from registered checkout
- fix(agent-task): persist queued worktree state

## [0.253.1] - 2026-06-22

### Changed
- Remove hidden lab command surface
- stabilize lab runner loop semantics expectations
- apply rustfmt after loop semantics rebase
- format lab contract descriptor assignment
- refactor(agent-task): split provider module
- centralize workload construction
- refactor(agent-task): reserve loop for durable controllers
- Unify Lab secret env handoff
- Add visible command manifest surface
- declare mutation patch capture
- Type agent-task discovery command args
- Remove deprecated file upload command

### Fixed
- remove playground/codebox ecosystem leaks from failure detection
- drop stale workload label helpers
- score preferred runners by readiness
- unify offloaded run evidence identity

## [0.253.0] - 2026-06-22

### Added
- feat(agent-task): concise Codebox provider preflight diagnostics (#5561)

## [0.252.1] - 2026-06-22

### Changed
- split github.rs god-file into modules (#5891)
- thin command adapters, move logic to core (#5902)
- extract shared field groups (#5899)
- Sync Lab runtime components from providers

### Fixed
- Fix changed-file clippy findings
- Fix Lab runtime component lint

## [0.252.0] - 2026-06-22

### Added
- feat(agent-task): surface backend selection and source before dispatch
- feat(agent-task): consistent discovery + list pagination

### Changed
- de-hardcode ecosystem literals (#5897)
- consolidate parallel git probe impls (#5901)
- Guard release tags behind default branch
- Add fuzz-safe lifecycle contracts
- cheapen homeboy quality gates
- Classify agent-task promote safety metadata
- Export fuzz manifest config
- simplify observation output runtime
- Unify Lab route contract policy
- Improve command safety manifest metadata
- Refine agent task runtime contracts
- Clarify generic fuzz campaign contract

### Fixed
- remove dead code in worktree (#5898)
- fail closed on off-branch release tags
- Fix lifecycle contract lint failures
- Fix fuzz sidecar manifest expectation
- repair observation runtime rebase
- prepare runner source checkout
- Fix Lab extension sync capability preflight
- Fix runtime status normalization borrow
- Fix runner lifecycle handoff contracts

## [0.251.0] - 2026-06-22

### Added
- feat(agent-task): reconcile/flag stale active Lab runs
- feat(agent-task): report secret-source readiness in auth status

### Changed
- Add fuzz operation family taxonomy
- Add fuzz coverage skip summaries
- Materialize Lab @file inputs

### Fixed
- fix(agent-task): carry dispatch component contracts
- keep artifact roots runner-local

## [0.250.4] - 2026-06-22

### Changed
- move worktree process execution into core service (#5879)
- move ecosystem literals out of dead_code detector (#5876)

## [0.250.3] - 2026-06-22

### Changed
- dedupe branch_slug into core (#5867)
- de-hardcode ecosystem validate/format fallbacks (#2240)

## [0.250.2] - 2026-06-22

### Fixed
- remove dead code mark_failed in phase_timing (#5863)
- unify parallel implementations (#5849)
- resolve correctness findings in deploy/release (#5852)

## [0.250.1] - 2026-06-22

### Changed
- Pass rig fuzz workload invocation context
- Apply Enterprise proxy to release gh calls
- Add fuzz replay metadata contract
- Improve Lab registry drift diagnostics
- Fail release packages missing frontend assets
- Validate file dependencies before release package
- Reuse release assets during deploy
- Ignore generated release artifacts in deploy gate
- Add CI failure triage digest
- Add fuzz inventory artifact contract
- Add dependent PR refresh helper
- Explain PR merge readiness states
- Add CI failure log triage helper
- Improve PR CI status next actions
- Support generated controller materialize specs
- Add ordered PR landing rebase plans
- Make changed-since Lab routing use git scope
- Persist fuzz run evidence records
- Add PR landing train command
- Add baseline-red differential CI gate
- Add PR CI readiness triage summary
- Refine PR landing blocker summary
- Add PR fleet landing helper
- Surface rustfmt files in lint failures
- Add PR mergeability reconcile command
- Handle baseline-red differential CI results
- Write structured lint test failure sidecars
- Apply current Rust formatting
- Add generic deterministic loop primitives

### Fixed
- resolve dead-code in phase_timing (#5844)
- Fix Lab offload contract borrowing
- Fix controller reconciliation import
- actually replace active binary on --method source and fail loudly if swap fails (#5772)
- Fix controller proof spec validation
- Fix agent task prompt command results
- Fix deterministic loop checkpoint borrows

## [0.250.0] - 2026-06-22

### Added
- require declared proof artifacts
- support manifest-only fuzz capability
- extend fuzz data contracts
- expose lifecycle contracts
- add GitHub Actions scope resolver in core (#2915)
- secure reverse runner broker authentication and pairing (#2990)
- feat(agent-task): add core deterministic loop primitive
- add core CI runner orchestration (slice, #2913)
- feat(agent-task): expose public fanout primitive
- execute extension fuzz runners
- support rig-declared workloads
- own the CI autofix transaction in core (#2916)
- add generic fuzz command skeleton
- record materialization proof metadata
- summarize fuzz coverage artifacts
- feat(agent-task): bind fanout child runs to artifacts
- add generic outcome threshold presets
- add product-neutral fuzz contracts

### Changed
- Make changed-since Lab offload use precomputed scope
- Reconcile stale runner jobs after restart
- Add PR landing triage dashboard
- Add queue-friendly worktree fanout helper
- Document architecture cleanup boundaries
- Refine runner workspace artifact contracts
- Add fuzz coverage completeness gates
- Add agent task prompt store
- Add runner workload contract metadata
- Add fuzz primitive contract surfaces
- Format Rust sources
- Add review audit profile override
- Prefer runner evidence lineage over timestamps
- route fleet metadata through command adapter
- Fail release planning when remote tag already exists
- Restore checkout after failed releases
- Fail project deploy readiness on missing component paths
- Refactor agent task Lab handoff parsing
- Make runner active-job status explicit
- Prune duplicate CLI surfaces
- Centralize GitHub CLI client handling
- Guard scoped checks from self-check fallback
- remove codebox-flavored provider fixtures
- Add fuzz replay skeleton
- neutralize product-specific fixtures
- refactor(agent-task): catalog provider discovery
- preserve reverse worker result artifacts
- centralize command descriptor metadata
- test(agent-task): align lab contract regression
- centralize supported contract labels
- skip redundant release quality work
- hide lab shortcut from advertised surface
- clear remaining structural findings (#5645)
- split god-files to clear structural findings (partial, #5645)
- Add controller dispatch provider config override
- migrate whole-tree detectors onto shared snapshots
- make test coverage and vacuity detectors language-agnostic (#2841)
- finish artifact releases through homeboy action

### Fixed
- unify parallel implementations to clear findings (#5711)
- resolve dead-code findings outside fleet files (#5665)
- remove core agnostic-source leaks (partial, #5664)
- Fix runner active job imports
- Fix deploy default tagged source planning
- require minor for release-train patch ranges
- populate detached exec handoff fields
- fix file edit dry-run contract
- restore main test compile
- fix(agent-task): update providers test args
- fix(agent-task): export catalog dispatch helpers
- repair compile drift after main updates
- repair rebased runner compile drift
- align exec fixtures with handoff options
- restore PR compile compatibility
- resolve compiler/dead-code findings
- DRY duplication and near-duplication findings
- clone exec artifacts before job move
- avoid stored failure context field
- pass results file contract to runners
- satisfy contract label lint
- surface Lab offload failure context
- ingest runner results file
- fix(agent-task): signal live run process trees
- fix(agent-task): guard lab-only fanout handoff
- fix(agent-task): honor loop git workspace contracts
- fix(agent-task): preflight loop verify gates
- fix(agent-task): fail fast on runner backend readiness
- fix(agent-task): route queued lab runs on runner
- fix(agent-task): reject empty required typed artifacts
- fix(agent-task): restore main CI after loop fanout
- centralize artifact viewer descriptors
- surface generic coverage proof cues
- Fix Lab changed-scope quality offload
- resolve thin-adapter and field-pattern findings (#5647, #5642)
- support lab runner routing
- pass path for ad-hoc verification
- strengthen vacuous tests to clear test_quality findings (partial, #5646)
- resolve failing test (#5650)
- fix(agent-task): update scheduler fuzz artifact fixture
- fix(agent-task): update fanout artifact fixture
- keep findings identical after shared-snapshot migration
- update self-check lint args

## [0.249.0] - 2026-06-21

### Added
- add explicit refresh/setup mode for CI to call core instead of hardcoding (#2917)
- feat(agent-task): surface controller acceptance gates
- feat(agent-task): add generic artifact roles
- feat(agent-task): add controller from-spec doctor
- summarize synced workspace source
- feat(agent-task): summarize controller runs

### Changed
- scope changed-scope detectors to changed files to avoid timeout (#3609)

### Fixed
- fix(agent-task): improve controller resume commands
- fix(agent-task): clarify provider id selector
- classify differential failure origins

## [0.248.1] - 2026-06-21

### Fixed
- update self-check lint args

## [0.248.0] - 2026-06-21

### Added
- highlight key artifacts in summaries

### Changed
- clear remaining structural finding (#5577)
- split god-files and high-item-count files to clear structural findings (partial, #5577)

### Fixed
- fix(agent-task): report provider selector mismatches
- clear remaining field-pattern and intra-method-dup findings (#5576, #5583)
- repair tests broken by structural module splits (#5599)
- summarize regression threshold metadata
- fix(agent-task): validate command envelope proofs
- surface bench prepare failure details
- remove dead code findings (#5581)
- fix(agent-task): summarize controller resume failures

## [0.247.6] - 2026-06-21

### Changed
- extract repeated field groups into shared structs (#5576)
- Mark failed bench hotspots in run summaries
- refactor(agent-task): delegate controller execution policy to reusable core service (#4303)

### Fixed
- remove core agnostic-source boundary leaks (#5580)
- capture version verifier output
- resolve test-phase failure (#5578)
- accept materialized controller gates
- fix(agent-task): materialize symlinked plan dependencies for Lab offload (#3913)
- resolve intermittent 502s for parallel static asset requests (#4062)

## [0.247.5] - 2026-06-21

### Changed
- resolve structural findings (#5558)
- extract agent-task provider preflight from lab offload god-module to harden API boundary (#4303)

### Fixed
- fix(agent-runtime): prefer extension runtimes over stale cache
- fix(agent-task): add generic provider preflight diagnostics
- validate runtime provider discovery on install
- fetch direct artifacts as bytes
- fail stale runner upgrade reports

## [0.247.4] - 2026-06-21

### Fixed
- resolve failing test (#5559)

## [0.247.3] - 2026-06-20

### Fixed
- fix(agent-task): fail missing typed artifact outcomes

## [0.247.2] - 2026-06-20

### Changed
- Surface bench coverage summaries

### Fixed
- Fix bench coverage summary checks

## [0.247.1] - 2026-06-20

### Fixed
- DRY intra-method duplication (#5546)

## [0.247.0] - 2026-06-20

### Added
- persist trace compare pair artifacts as first-class evidence (#4233)
- support non-blocking preview-consumer runs for held preview URLs (#4485)
- add post-deploy front-end smoke check to catch runtime-fataling releases (#5471)

### Changed
- resolve structural findings (#5547)
- resolve structural finding in bench/parsing (#5517)
- Apply bench hotspot formatting
- Avoid command helper type classification
- Align bench hotspot helper names
- Keep bench hotspot fixtures generic
- Surface bench hotspots in summaries

### Fixed
- read artifact-backed metrics in browser evidence compare (#4621)
- handle macOS dark-wake keychain failure in secret resolution (#4162)
- align homeboy file root with deploy plugin paths (#5456)
- resolve failing test (#5536)

## [0.246.1] - 2026-06-20

### Changed
- Carry controller workflow artifacts forward
- split god-files to clear structural findings (#5492)

### Fixed
- make release commit+tag concurrency-safe against base-branch races (#5502)
- narrow shared scripts lifecycle install after helper migration (#4907)
- remove core agnostic-source boundary leaks (#5504)
- resolve main lint break (rustfmt violation in bench parsing test)
- remove domain term from bench fixture
- remove core agnostic-source boundary leaks (#5490)

## [0.246.0] - 2026-06-20

### Added
- add generic phase-level timing spans for hot commands (#3002)
- auto-merge generated baseline-only homeboy.json conflicts (#3518)
- feat(agent-task): add one-command cook readiness repair (#4864)
- expose authoritative binary/runtime view across controller and runners (#4861)
- add artifact get command
- tag output variant
- require apply for exec
- enrich lifecycle inspection
- add phase metadata
- tag output variants
- expose retrieval capability
- expose reverse artifact metadata
- require apply for risky modes
- guard mutating api requests
- add reverse claim reconciliation route
- deepen command manifest metadata
- interrupt reverse jobs on cancel
- require apply for destructive commands
- expose safety manifest json
- mirror reverse broker evidence
- propagate reverse cancellation
- add command safety manifest
- add thin-command-adapter enforcement detector (#4384)
- compact default output + surface artifacts in run summaries (#3257, #3260)
- surface reverse broker jobs
- add lifecycle for bundled/retired components
- feat(agent-task): surface codebox provider failure diagnostics and artifact refs

### Changed
- Allow source upgrades from detached checkouts
- Use source checkout identity for runner upgrades
- Apply rustfmt to pnpm provider fix
- Use pnpm workspace roots for dependency installs
- Preserve invalid bench artifact paths for validation
- Require git Lab workspace for explicit controller backends
- Hide internal commands from public surface checks
- Require git Lab workspace for patch controller dispatch
- Apply rustfmt after main merge
- Ignore inline bench artifact payloads
- Preserve explicit bench failure classifications
- consolidate command surface checks
- introduce execution plan
- envelope agent task text specs
- Apply rustfmt to current main
- re-trigger
- centralize enum dispatch via methods on the enum
- remove/narrow dead code flagged by audit
- Normalize discovered workload JSON scenario IDs
- ratchet safety surfaces
- harden cache invalidation
- apply cargo fmt to unblock CI lint gate
- Normalize workload JSON bench scenario IDs
- Reject truncated Lab runner output
- dedupe summary-command JSON accessors into shared helper
- check docs manifest drift
- cache entity suggestions
- Format runner evidence files
- collapse redundant audit and output checks
- cache loaded config snapshot
- Expand rig extension settings for bench components
- normalize artifact refs
- centralize support summary
- move orchestration to core services for thin adapters
- purge ecosystem literals from upstream_workaround detector
- refactor(runner,release): dedupe near-duplicate + parallel-implementation helpers
- add PR profile
- reuse bot identity constant
- remove dead code + unused imports flagged by audit
- Index controller child evidence
- avoid eager startup probes
- add typed provider config envelope
- reduce quality gate work
- reuse changed file preflight
- add transport selector
- batch remote capability probes
- refactor(agent-task): split runner policy module
- cache hot git probes
- surface active jobs in status
- query artifact rows in sql
- extract lab offload workspace stage
- centralize command contract labels
- Persist bench matrix parent runs
- split god files + dedup + add remote-exec preflight
- Improve Lab runner readiness selection

### Fixed
- resolve thin command adapter finding (#5493)
- resolve failing test (#5494)
- DRY intra-method duplication to clear findings (#5491)
- guard against missing committed lockfile shipping stale git deps (#5426)
- stop lint-autofix from pushing to PR branch mid-review (#3819)
- strengthen vacuous command-surface test (#5479)
- resolve failing test (#5477)
- unify parallel implementations to clear findings (#5421)
- strengthen vacuous tests to clear test_quality findings (#5423)
- eliminate docs/changelog.md multi-PR conflict surface (#4876)
- report accurate deployed ref when HEAD is ahead of tag (#5456)
- reclaim target/ dirs for merged worktrees to prevent disk fill (#4875)
- allow bypassing preflight.package build-structure validation (#5425)
- treat CLEAN-with-zero-checks PR state as not-mergeable (#4872)
- Fix from-spec cwd fallback in snapshot workspaces
- Fix dispatch workspace fallback for stale cwd
- Fix bench run artifact diagnostics
- Fix controller dispatch cwd portability
- ignore failed inventory-only results
- Fix release workflow input reuse
- remove unused daemon_api_post re-export breaking lint
- add remote-exec path-translation + capability preflight
- resolve command audit findings
- Fix current-main test formatting
- Fix audit workflow test args
- add missing profile field to AuditRunWorkflowArgs test initializers (#5396)
- Fix artifact reference runner token parsing
- make status job enrichment tolerant of unreachable broker
- bound output capture with truncation metadata
- enforce reverse claim leases
- satisfy transport lint
- fix(agent-task): satisfy controller split lint
- annotate extracted offload stages
- satisfy contract label lint
- satisfy artifact query lint
- fix(api-jobs): update remote runner test claims
- format command surface test
- format reverse worker test
- export cached release helper
- keep reverse worker exec local
- align job store tests with claim leases
- format runner facade exports
- export job cancel through facade
- use runner facade for job cancel
- include claim id in daemon lifecycle test
- align worker test session fixture
- restore reverse cancel test compatibility
- materialize/resolve Codex provider plugin path for Codebox recipes
- bound command output capture with truncation metadata
- satisfy execution context clippy
- complete quality check compatibility
- unblock quality checks
- call cancellation helper from core
- compile cancellation command
- enforce concurrency limit when claiming jobs
- enforce remote job claim leases
- execute claimed jobs worker-local
- route job cancellation by transport

## [0.245.0] - 2026-06-19

### Added
- signal Lab auto-offload target and clarify remote failures (#3815)
- feat(agent-task): surface root-cause diagnostics in failure output (#3806)
- restart declared resident services after binary swap (#5197)

### Changed
- Document list command
- Normalize agent task provider contract fields
- reuse changed scope across stages
- extract core git intent helpers
- cache planning git probes
- purge ecosystem literals from core detectors + commands (#5232, #5233)
- add scoped audit groundwork
- centralize changed scope preflight
- introduce run service boundary
- mark display-only plan dependencies
- dedupe git_probe_path and path-resolution helpers (#5237, #5239)
- remove redundant dead-code markers and unused fns (#5250)
- centralize output file writing
- remove/narrow dead code flagged by audit (#5234)
- refactor(agent-task): split agent_task_controller_service god file + dedup (#5208, #5207)
- Resolve provider secrets before Lab run-plan offload
- reuse contract support copy
- extract offload workspace planning
- make active runner jobs opt-in
- cache standalone config fallbacks
- share JSON envelope descriptor
- reduce artifact IO overhead
- Refactor git process helpers
- cache explicit tag fetches
- Keep workflow abilities out of provider capability gates
- Execute loop retry and request changes actions
- Allow controller dispatch defaults at runtime
- cache git drift during status
- reuse central git helpers

### Fixed
- remove duplicate self-check changed-file fields
- add missing precomputed_changed_files to LintArgs/TestArgs initializers (#5266)
- Fix self check test args
- unblock base test bootstrap
- complete quality check compatibility
- unblock quality checks
- neutralize agent runtime package env
- require fresh reverse heartbeat
- install shared runtime agent CI assets
- import dependency kind in spec compiler
- keep runtime product names out of core
- support controller Codebox contracts
- set dependency kind on agent task steps
- keep run service import private
- import Path for review output writer
- cache upstream drift by git root
- avoid extension loading for root help/version
- preflight agent-task loop providers
- bound command output capture with truncation metadata (#5238)
- accept named refs after extension sync
- repair core_owned_source_stays_language_and_framework_agnostic after dependency-materialization comments (#5227)
- isolate per-run workspaces to prevent cross-run contamination (#4393)
- materialize worktree dependencies before verify gate (#3771)
- repair core_owned_source_stays_language_and_framework_agnostic failure (#5217)
- capture write-fix patch in lint/refactor offload results (#4315)
- fix(agent-task): align cook preflight with providers --runner resolution (#4860)

## [0.244.0] - 2026-06-19

### Added
- add deterministic loop primitives
- feat(agent-task): validate controller proof artifacts

### Changed
- refactor(agent-task): split structural god files + dedupe dispatch field group (#5181, #5187)
- Allow workflow dependencies outside artifact references
- test(agent-task): keep proof fixtures runtime neutral

## [0.243.0] - 2026-06-19

### Added
- feat(agent-task): materialize policy result inputs

## [0.242.0] - 2026-06-19

### Added
- feat(agent-task): compile artifact graph edges
- feat(agent-task): materialize loop specs
- feat(agent-task): expose controller events command
- compile controller loop fanout sections
- feat(agent-task): add repo-local gate executor
- compile repo loop specs into agent task plans
- feat(agent-task): classify and retry transient provider timeouts

### Changed
- refactor(command-contract): dedupe output descriptor field group
- trim filter audit footprint
- keep filter predicates on args
- skip remote probes for local filters
- refactor(agent-task): trim scheduler wait audit footprint
- refactor(agent-task): keep scheduler timeout helper internal
- perf(agent-task): wait until scheduler deadlines
- Warn on oversized patch releases
- cover hidden top-level parser commands
- remove product-specific runtime fixtures
- trim process snapshot audit footprint
- move artifact index summaries to common
- keep process watch polling on state
- batch rig artifact indexes
- share process snapshots across watchers
- Add control-plane agent tool dispatch
- route migrated JSON commands through adapters
- Add deterministic loop terminal outcomes
- build module surfaces from snapshots
- perf(agent-task): wake scheduler on cancellation
- route dispatch through registry
- remove dead code + fix adapter naming
- reuse codebase map snapshots
- perf(agent-task): reduce scheduler polling wakeups
- register json command families

### Fixed
- correct pipeline settings-env fixture to stay runtime-agnostic (#5184)
- capture liveness once to fix status_refresh race
- fix(agent-task): keep malformed provider output permanent
- use generic target artifact kind
- fix(agent-task): remove duplicate loop producer lookup
- surface extension command health

## [0.241.2] - 2026-06-18

### Changed
- split god files + dedupe field patterns
- purge org-specific literals — keep proxied-git support org-agnostic
- expose adapter output descriptors
- cover nested command surface
- batch artifact lookup
- reduce walker metadata overhead
- cache resource metric constants
- reuse entities on load misses

### Fixed
- reuse process snapshots across watchers

## [0.241.1] - 2026-06-18

### Changed
- Add agent task loop definition compiler

### Fixed
- reconnect stale runner daemons after upgrade
- tolerate missing cleanup paths

## [0.241.0] - 2026-06-18

### Added
- auto-clean self artifacts during cleanup

### Changed
- extract Lab orchestration and extension inference into core
- extract observation and artifact logic into core services

### Fixed
- catch partial Homeboy temp targets

## [0.240.0] - 2026-06-18

### Added
- feat(agent-task): add runtime materialization contract
- feat(secret-env): add deterministic plan diagnostics

### Changed
- Avoid generic secret env default helper
- Attach runtime materialization plans to providers
- Inline secret env resolver callback type
- Keep runtime manifest helpers internal

## [0.239.1] - 2026-06-18

### Changed
- resolve audit findings — dedup + remote-exec preflight (#5089, #5091, #5092, #5093)
- dedupe repeated field patterns + fix runs corpus test (#5090, #5088)

### Fixed
- expose bench settings to prepare commands
- exclude agnostic-registry files from core-agnostic-source policy (#5095)

## [0.239.0] - 2026-06-18

### Added
- include temp homeboy checkout targets
- include detached self temp artifacts
- add self artifact cleanup
- feat(agent-task): record patch promotion status
- detect merged-but-not-live code (merged → released gap)
- feat(agent-task): add generic tool control-plane contract
- feat(agent-task): resolve provider executable readiness
- feat(agent-task): export provider contract metadata
- feat(agent-task): add workspace materialization specs
- feat(agent-task): pass canonical secret env plans to providers
- resolve executable env aliases
- add declarative capability requirements
- add generic command execution plans
- feat(agent-task): materialize component worktree requests
- define artifact manifest descriptors
- add detector profile config
- centralize target resolution policy
- support runner-side service declaration for Lab offload
- add reusable phase templates
- add executable requirements
- materialize package template variants
- clarify apply change contract
- feat(agent-task): export core contract metadata
- feat(agent-task): expose provider capability contract
- add process path containment primitives
- add artifact evidence contract primitives
- feat(agent-task): declare timeout artifact contracts
- feat(agent-task): plan controller specs

### Changed
- refactor(agent-task,runner,lab): resolve audit findings — dedup, field patterns, preflight, thin adapters (#5069, #5068, #5067, #5071, #5077, #5078)
- test(core-agnostic): neutralize wordpress-plugin fixture kind to keep test-content baseline at 81 (#5075)
- refactor(agent-task,lab): resolve audit findings — dedup, dead code, field patterns, preflight (#5050, #5040, #5048, #5049, #5052, #5011)
- make git_sync private-remote test hermetic (#4980)
- extract module to reduce top-level item count (#4965)
- Add generic agent runtime contract mapping
- Formalize argv command invocations
- purge ecosystem literals from core detectors via config (#2842)
- add generic arg transform spec
- centralize runner support labels
- route text presentation explicitly
- generalize artifact input writing
- route fleet output through typed adapter
- remove dead code flagged by audit
- neutralize rig fixture names
- share runner config spec
- add secret env contract resolver
- refactor(agent-task): split god file and add compact status summary

### Fixed
- provision provider file secret sources
- fix(agent-task): normalize runtime typed artifacts
- improve rig dependency offload recovery
- omit xattrs from runner snapshots
- fix(agent-task): support provider command argv
- make source snapshot policy configurable
- Fix lab cook provider secret hydration
- fix(agent-task): preserve provider manifest metadata
- fall back when direct invocation cannot spawn
- repair runner-upgrade test regressions after #4956
- fix(agent-task): honor provider fallback secrets in lab
- fix(agent-task): use provider sources for readiness
- bound reviewer-facing artifact evidence
- fix(agent-task): read provider json secret sources
- realign source-built runner binaries by identity

## [0.238.0] - 2026-06-17

### Added
- bundle compare evidence across scenarios
- execute scripts through runner exec
- add declarative requirement steps
- add --run-id and warn on unknown setting keys (#4477, #4478)
- feat(agent-task): add typed artifact primitives
- add portable evidence manifest schema
- feat(agent-task): add secret env plan primitive
- add generic run lifecycle record
- feat(agent-task): add runtime selection envelope

### Changed
- extract core review service
- test(agent-task): cover nested provider secret sources
- reuse core git primitives
- centralize temp-dir and git fixture scaffolding (#4866)
- Preserve runner agent-task observability

### Fixed
- fix(agent-task): normalize artifact declarations
- fix(agent-task): resolve provider credential sources
- retry transient SQLite lock on runner exec persistence (#4863)

## [0.237.0] - 2026-06-17

### Added
- emit machine-readable run refs
- add shared artifact evidence refs

### Changed
- refactor(command-contract): simplify command output descriptors (#4869)
- simplify runner upgrade failure and path realignment (#4870)
- dedupe entity listing and write paths (#4867)
- share agent task argv editing
- share tool metadata registry
- consolidate agent-task argv materialization helpers (#4868)
- keep agent runtime fixtures generic
- share core git output helpers
- keep nested-tree replace tests runtime-agnostic
- make core detectors and deploy/release language-agnostic

### Fixed
- persist agent task recovery plans
- fix(agent-task): allow lab retry runs
- fix(agent-task): dedupe missing runner secret_env names across plan tasks (#4865)
- fix(agent-task): surface failure diagnostics
- fix(agent-task): preserve from-spec cwd context
- install agent runtimes into canonical root
- enforce agent runtime provider contracts
- pass default provider config to Lab agent tasks
- name lab runner in resource policy guidance
- preserve portable config precedence
- add plain helper path output
- repair stale runner path homeboy
- ignore generated source metadata dirt
- make agent runtimes canonical
- include lint findings in pr digest
- improve resource policy rerun guidance
- ignore ci artifacts for autofix sources
- recover from advanced remote and expose exact release body
- robust same-filesystem replace for nested package trees

## [0.236.1] - 2026-06-16

### Fixed
- preserve project component local path

## [0.236.0] - 2026-06-16

### Added
- discover AI runtime providers

## [0.235.1] - 2026-06-16

### Fixed
- materialize shared runtime assets
- resolve agent task default backend from policy
- fix(agent-task): require declared default backend

## [0.235.0] - 2026-06-16

### Added
- generic managed runner-source primitive + drift doctor checks

### Fixed
- preflight Lab agent-task runner secrets
- fix(agent-task): preserve controller dispatch workspace context
- inline provider-config @file before offload and accept --runner on lab commands

## [0.234.0] - 2026-06-16

### Added
- discover standalone agent runtimes

### Added
- generic, runtime-agnostic managed runner-source primitive that keeps an extension-declared git checkout synced on the Lab runner, plus a runner doctor check that warns when a managed source is missing, tracks the wrong remote, or resolves to a non-canonical checkout outside its declared root (#3818, #4140)

### Fixed
- resolve rig component paths to the runner-side materialized checkout during Lab offload so remote `${components.<id>.path}` checks no longer fail against the controller path (#3766)
- expand portable `~`/`~/...` rig dependency checkout roots to an absolute runner home path so the materialized remote path is never a literal `~` directory (#3767)
- snapshot a dirty/untracked Lab rig dependency working tree as an explicit overlay under `--allow-dirty-lab-workspace` instead of refusing it, with dirty-vs-clean provenance recorded in workspace metadata (#3765)
- surface declared-vs-resolved paths and actionable hints on remote rig check-file failures so unexpanded component-path tokens and unresolved `~` are diagnosable
- materialize rig component paths on the runner for offload (#3766, #3767, #3765)
- preserve job terminal status across daemon restarts

## [0.233.0] - 2026-06-16

### Added
- discover agent runtime manifests

### Fixed
- derive repo loop artifact dependencies
- match agent task providers by extension alias

## [0.232.5] - 2026-06-16

### Fixed
- preflight agent-task runner secrets
- reject local extension parity auto-sync

## [0.232.4] - 2026-06-16

### Fixed
- realign source runner binary path
- reconcile changed agent task specs

## [0.232.3] - 2026-06-16

### Fixed
- forward source path to runner upgrades
- allow write when checkout is dirty only with Homeboy CI artifacts
- diagnose stale lab provider binaries
- refresh lab runner on provider drift

## [0.232.2] - 2026-06-16

### Changed
- disable PR autofix explicitly

### Fixed
- guide dirty lab cook checkouts to worktrees
- surface npm stderr in package failure + retry transient failures (#3238)
- propagate nested executor terminal_state failures in run-plan (#4683)
- omit empty-URI artifact refs from agent-task status (#4400)
- allow write-mode refactor/lint-fix when the checkout is dirty only with Homeboy-owned CI artifacts so autofix-on-failure is not blocked by its own generated output (#4684)

## [0.232.1] - 2026-06-16

### Changed
- keep release auto-refactor advisory
- align post-merge failure expectations
- harden preview bootstrap forwarding regression

### Fixed
- enforce required controller artifacts
- reject parent-relative remote_path escapes at preflight (#3488)
- fail closed when release gates bypass Lab routing (#4603, #4605)
- report success:false when a release is skipped (#4316)
- surface code-production metrics in agent-task review/status
- restore main quality gates
- allow runner-hosted agent task recovery
- mark tunnel service cwd runner-resident
- mark runner-hosted agent-task execution
- keep agent-task inspection read-only
- stop lab offload using source self command
- require git checkout for offloaded patch agents
- store agent-task run status durably
- recover stale controller child runs
- preserve runner-side tunnel service paths
- redact runner exec environment output
- refresh stale runner daemon sessions
- keep agent task settings contract generic
- warn on stale symlinked extension clones after sudo upgrade
- forward agent task global settings
- surface degraded tunnel service status
- do not report cook success when all patch artifacts are empty (#4610, #4613)
- reject empty/incomplete agent-task cook results
- materialize agent task provider refs
- reject malformed agent-task totals in listings
- improve config set string UX
- accept artifact workflow dependencies
- accept keyed controller spec maps
- release lint preflight treats harness errors as warnings (#4586)
- preserve nested rig package roots
- refresh tunnel liveness after readiness
- fail agent task on nested executor failure
- stream preview client artifact bodies
- tolerate malformed agent task status records
- preflight lab agent-task providers
- block lab offload on stale runner drift
- distinguish agent task patch candidates
- detect lab agent-task provider drift
- skip extension-gated components in --check instead of aborting the whole pass
- reflect terminal runner exec handoff state
- clarify rig install reinstall flags
- clarify ready_to_deploy as git-state-only, not a target diff (#4588)
- github.release must fail when no release object is created (#3541)
- fail loudly when an artifact deploy can't be verified to land (#3608)
- infer controller spec workspace
- skip npm publish for private packages instead of failing on EPRIVATE
- retry version read-back to avoid false-negative on binary swap
- map workflow bench artifacts from origin

## [0.232.0] - 2026-06-15

### Added
- compile repo loop workflow contracts
- compile repo workflows through controller dispatch

### Changed
- prove generic controller from-spec resume

### Fixed
- forward preview bootstrap redirects
- surface lab runner homeboy binary refresh
- route agent-task auth status to runners
- execute generic controller actions
- write output envelopes atomically

## [0.231.0] - 2026-06-15

### Added
- initialize controllers from repo loop specs
- add guarded --retag to recover a stale release tag

### Fixed
- recover stale runner homeboy paths
- skip repeated failed release attempts
- materialize runner-local preview services
- skip npm publish for packages marked `"private": true` (EPRIVATE) instead of failing the release

## [0.230.0] - 2026-06-15

### Added
- support `artifact_path` override on version targets so deploy artifact verification resolves against the shipped path (e.g. compiled `build/<block>/block.json`) instead of the source bump path (`blocks/<block>/block.json`)
- preserve component contracts in agent tasks
- carry extension phase timing evidence

### Changed
- Add durable PR ownership loop
- Resolve runner secrets and force SSH exec
- Serve run artifact URLs from artifact origin
- report managed validation dependencies
- Fail fast on delegated runner failures in captured exec
- Refactor provider-specific Lab contracts out of Homeboy core defaults
- Support Lab offload for preview consumers
- surface waiting extension phases in review output
- add changed-scope provider contract
- Prove tunnel preview readiness
- Move ecosystem defaults out of core source
- Add agent task discovery commands
- Keep Lab cook task payloads out of argv
- move agent task dispatch into service
- Surface active Lab runner jobs in run views
- Refactor Lab routing contracts
- move runs artifact cleanup into service
- centralize command output and contracts

### Fixed
- ignore generated homeboy lab output in dirty guard
- persist trace compare artifacts
- make 'no deployable components' hint actionable
- Fix main release gates
- resolve artifact version verification against shipped path (#4614)
- preserve agent-task json during lab offload
- ignore empty agent-task patch candidates
- forward runner secret refs to daemon jobs
- Fix declared parser test result sidecars
- persist validation progress ledgers
- pin deploy cleanup build exit sentinel
- align release skip no-tag assertion
- degrade runner upgrades with unresolved PATH drift
- box lab status output
- keep running evidence out of failed state
- support runner-owned preview tunnel orchestration
- format lab follow-up assertion
- normalize runner job PATH on runner host
- Fix no-op release planning bump handling
- surface Lab status follow-up context
- add raw runner exec output
- scope runner secret env resolution to selected commands
- fix bench artifact reference contract
- persist lab handoff run at dispatch
- print lab offload handoff on detach
- classify incomplete agent-task executor results
- support runner agent-task review
- report detached durable lab dispatch
- prefer extension-owned defaults contract
- Fix Lab patch and release outcome reporting
- make cargo cli verification unambiguous
- warn on runner doctor homeboy path drift
- Fix Lab offload timeout recovery guidance
- defer Lab run-plan secrets to runner
- classify PR CI state before merge
- accept forced source upgrades with new build identity
- allow release worktrees at default tip
- resolve runner-side observation runs
- clarify allow-local-hot routing
- label persisted trace run ids after offload
- accept parser adapter stdout results
- reject shallow controller git bundle sources
- route agent-task auth status to runners
- include service tunnel ids in list output
- fail broken declared parser adapters
- normalize agent task provider artifact roles
- route test result parsing through declared adapters
- declare trace toolchain provenance in manifests
- stabilize main release gates
- split output descriptors from lab policy
- support manifest-declared release preflights
- support runner agent task provider discovery
- inline agent task prompt files for Lab offload
- refresh runner rig sources before offload
- normalize bench diagnostic producer sources
- accept bench diagnostic severity
- keep active runner job metadata generic
- accept bench diagnostic details aliases
- expose lab cook run id before execution
- add runner job log tailing
- accept bench diagnostic code aliases
- verify lab extension sync revisions
- isolate extension replace clone temps

## [0.229.11] - 2026-06-14

### Changed
- extract Lab trace fetch refs
- harden artifact facade exports
- harden command contract facade boundaries
- route Lab agent-task bridge through facades

### Fixed
- surface agent task cook handoff
- summarize agent task cook output
- allow lab status runner selector
- detect stale PATH homeboy shadows
- promote runner JSON errors in Lab failures
- normalize Lab promotion patch paths
- classify cook output quality
- materialize lab extension sync sources

## [0.229.10] - 2026-06-14

### Fixed
- route Lab extension sync locally
- surface managed Lab follow-up commands
- add lab offload runner doctor scope
- add lab extension sync command
- install active binary for source upgrades
- tighten release and project orchestration UX
- fix lab cook runtime drift diagnostics

## [0.229.9] - 2026-06-14

### Changed
- extract run/artifact observation service from CLI adapter
- Extract agent-task controller execution into core service
- split Lab offload into focused service modules (#4304)
- make core::agent_tasks/runners facades explicit API groups (#4306)
- split command_contract by domain (#4307)

### Fixed
- accept noop lab mutation patches
- fix Lab changed-since base materialization
- fix final runner path realignment

## [0.229.8] - 2026-06-14

### Fixed
- fix runner path realignment after upgrade

## [0.229.7] - 2026-06-14

### Changed
- guard dirty Lab git workspaces

### Fixed
- fix runner upgrade path realignment

## [0.229.6] - 2026-06-14

### Changed
- Extract agent-task service orchestration
- Narrow core access behind facade modules
- Refactor command output handling
- Introduce typed command adapter contract

## [0.229.5] - 2026-06-14

### Changed
- refactor cli runtime orchestration
- move command contracts out of cli surface

## [0.229.4] - 2026-06-14

### Changed
- Auto-sync stale runner extension parity
- Preserve detached runner git workspace revisions

### Fixed
- Fix invocation temp root user collisions
- exclude stale TypeScript build info from Lab snapshots

## [0.229.3] - 2026-06-13

### Changed
- Derive plan wrapper fields from HomeboyPlan
- Rename internal non-workflow plan structs
- Project agent task plans through HomeboyPlan
- Represent preview ingress plans with HomeboyPlan

### Fixed
- use vendor-neutral API examples

## [0.229.2] - 2026-06-13

### Changed
- project fanout and matrix through HomeboyPlan

## [0.229.1] - 2026-06-13

### Fixed
- add adaptive agent task concurrency
- drop stale controller action fallbacks
- serve workflow bench artifacts through public origins

## [0.229.0] - 2026-06-13

### Added
- orchestrate wpcom edit-page previews

### Fixed
- make preview consumer orchestration generic
- execute nested controller actions
- index workflow bench publication artifacts
- orchestrate generic visual compare evidence
- isolate runner parser tests from lab metadata
- add nested controller primitives
- execute controller pending actions
- materialize run-plan file specs for lab
- flag stale agent task controller actions
- fail closed controller runner policy
- allow trace compare to share rig lease
- pass settings to component bench scripts
- flag stale component checkout paths
- preserve Lab dependency source evidence
- keep extension updates local by default
- skip rig preflight during bench list discovery
- remap Lab JSON path settings
- enforce runner extension readiness parity
- preserve global runner for runs show
- defer drifted runner extension failures
- route runs list runner option
- accept runs list runner option
- complete native preview reverse channel

## [0.228.22] - 2026-06-12

### Fixed
- skip stale runner extension sync during upgrade
- scope runner extension sync by policy

## [0.228.21] - 2026-06-12

### Fixed
- preserve dotted bench matrix settings

## [0.228.20] - 2026-06-12

### Fixed
- store agent task secrets in global config

## [0.228.19] - 2026-06-12

### Fixed
- clarify runner secret env diagnostics
- support secret-safe runner env
- isolate runner process env
- scrub Lab WP Codebox env overrides
- cache public artifact URL validation
- generalize lab run idempotency guard
- keep mirrored Lab runs readable offline
- validate public artifact viewer URLs
- mirror timed-out Lab runner evidence
- stop duplicate Workflow Bench lab attempts

## [0.228.18] - 2026-06-12

### Fixed
- clarify ssh status and runner env diagnostics

## [0.228.17] - 2026-06-12

### Fixed
- remap Lab WP Codebox path settings

## [0.228.16] - 2026-06-12

### Fixed
- verify deploy artifact versions before upload
- resolve trace secrets once for child runs

## [0.228.15] - 2026-06-12

### Fixed
- clarify dirty Lab git sync remediation
- parse lab subcommands after global flags
- add keychain read diagnostics

## [0.228.14] - 2026-06-12

### Changed
- Keep doctor resources core agnostic
- Add preview asset fanout gate
- Add native preview tunnel client
- Add trace secret env hydration
- Keep trace preview lifecycle generic
- Stabilize native preview lifecycle test
- Add native trace preview lifecycle mode
- format selected bench parser tests
- warn on rig workload path expansion

### Fixed
- fix bench scenario discovery diagnostics
- add preview ingress operator plan
- add native preview tunnel auth claims
- add preview ingress tunnel server
- expose Homeboy build identity
- restart stale managed runner daemons
- project bench artifact viewer links
- preserve workspace ownership for root materialization
- surface artifact viewer links
- parse lab dispatch failures from stderr
- preserve branch for controller git sync
- route runner source git syncs through controller
- materialize runner source upgrades
- forward source upgrade options to runners
- scope bench discovery to selected scenarios
- preserve aggregate-only lab dispatch failures
- preflight trace public preview assets
- filter failed bench results before validation
- preserve lab agent-task dispatch failures
- allow lab extension updates
- filter selected bench scenarios before validation
- persist nested publication artifact refs
- fix trace preview port diagnostics
- surface advisory assertion failures
- fix trace target compare flag misuse

## [0.228.13] - 2026-06-11

### Changed
- keep publication artifact fixture generic

### Fixed
- fetch artifact-store publication refs
- index nested publication artifacts

## [0.228.12] - 2026-06-11

### Fixed
- persist Lab pre-dispatch agent task failures

## [0.228.11] - 2026-06-11

### Changed
- keep trace canonicality fixtures generic
- declare cwd materialization by provider

### Fixed
- preserve generic dispatch cwd validation
- accept installed trace extensions as canonical

## [0.228.10] - 2026-06-11

### Changed
- surface tracker provenance

### Fixed
- preserve nested rig paths in Lab offload
- initialize trace metrics in test results
- initialize trace metrics in remaining results
- repair trace metrics merge
- materialize codebox cook cwd as git checkout

## [0.228.9] - 2026-06-11

### Fixed
- fix rig check lab component path env

## [0.228.8] - 2026-06-11

### Changed
- Add trace metric compare guardrails

### Fixed
- fix trace compare canonical provenance
- fix trace parser producer fields
- fix browser evidence artifact variants
- fix agent-task failed provider evidence
- sync private lab workspaces through controller

## [0.228.7] - 2026-06-11

### Fixed
- clarify Lab runner wait timeout ownership
- clarify stale runner daemon recovery
- report bench warning child counts
- update bench artifact fetch hint
- reject non-git Codebox dispatch cwd
- allow lab agent-task inspection

## [0.228.6] - 2026-06-11

### Fixed
- harden runner upgrade sync diagnostics
- recompute trace exit after result processing
- install missing runner extensions during upgrade
- sync runners after same-version upgrade
- bundle agent task keychain secrets
- avoid upgrade runner flag collision
- honor parsed trace result status
- sync runner extensions during upgrade
- reject missing Lab extension revisions

## [0.228.5] - 2026-06-10

### Fixed
- infer Lab extension parity from agent-task providers
- reject stale Lab extension revisions

## [0.228.4] - 2026-06-10

### Fixed
- preserve trace compare proof target args
- allow cached up-to-date lab dependencies

## [0.228.3] - 2026-06-10

### Fixed
- preserve git refs for lab trace compare
- fail stale lab dependency worktrees

## [0.228.2] - 2026-06-10

### Changed
- allow homeboy artifact downloads

### Fixed
- fail unsafe lint fixer success states

## [0.228.1] - 2026-06-10

### Changed
- remove daemon listener race

### Fixed
- prefer Lab snapshots for rig bench offload

## [0.228.0] - 2026-06-10

### Added
- add agent task artifact loop primitives

## [0.227.9] - 2026-06-10

### Fixed
- tolerate cached Lab dependency fetch failures

## [0.227.8] - 2026-06-10

### Fixed
- select run-plan aggregate from mixed Lab stdout

## [0.227.7] - 2026-06-10

### Fixed
- keep Lab rig dependencies fresh

## [0.227.6] - 2026-06-09

### Changed
- Compare Codebox browser evidence metrics

### Fixed
- harden Lab run-plan path remapping

## [0.227.5] - 2026-06-09

### Fixed
- remap run-plan payload paths for Lab offload
- forward run-plan secrets for Lab offload
- surface in-flight lab daemon disconnects
- stage run-plan files for Lab offload

## [0.227.4] - 2026-06-09

### Fixed
- discourage dependency gate bypasses
- support Lab offload for agent-task run-plan

## [0.227.3] - 2026-06-09

### Changed
- name PR verification labels
- name PR body AI model fallback
- clarify PR verification bullets
- centralize PR body empty labels
- reuse proof gate status labels
- remove stale corpus import

## [0.227.2] - 2026-06-09

### Changed
- centralize proof runner labels
- centralize proof gate scope labels
- centralize CI-required proof gates
- surface lab offload proof metadata

## [0.227.1] - 2026-06-09

### Fixed
- cancel runner jobs on wait timeout

## [0.227.0] - 2026-06-09

### Added
- add agent-task loop controller state

## [0.226.1] - 2026-06-09

### Fixed
- clarify core agnostic boundary failures

## [0.226.0] - 2026-06-09

### Added
- add rig package checks and workload defaults

### Changed
- surface plan gate results in lab metadata
- normalize gate result plumbing

### Fixed
- keep lab prerequisites extension-owned
- add bench phase memory attribution
- preflight lab bench runtime prerequisites
- make bench lab routing fail closed

## [0.225.2] - 2026-06-09

### Changed
- anchor gates and proof in homeboy plans

### Fixed
- sync source-built provider CLIs for lab tasks

## [0.225.1] - 2026-06-09

### Fixed
- remap lab provider config file paths

## [0.225.0] - 2026-06-09

### Added
- add Homeboy proof envelope

### Changed
- keep Lab workspace fixtures generic

### Fixed
- make agent-task proof provenance explicit

## [0.224.1] - 2026-06-09

### Changed
- keep lab workspace fixtures generic

### Fixed
- support dotted bench setting overrides
- tighten Lab cook loop discovery
- keep agent task PR guardrails generic
- report iterator PR guardrails
- allow agent-task loop Lab offload
- resolve bench shared-state artifacts
- preserve artifact get output bytes
- capture bench memory and responsiveness evidence

## [0.224.0] - 2026-06-08

### Added
- expose normalized bench gate results

### Changed
- Lab offload: sync runtime_overlays sources to the runner

### Fixed
- fix bench workload status aggregation
- record clean trace toolchain provenance

## [0.223.1] - 2026-06-08

### Changed
- Lab offload: sync + remap provider-config local paths to the runner

## [0.223.0] - 2026-06-08

### Added
- add agent-task cook loop controller
- add reverse runner worker loop

### Fixed
- align reverse worker with broker result fields

## [0.222.23] - 2026-06-08

### Fixed
- expand runner dependency tilde paths

## [0.222.22] - 2026-06-08

### Fixed
- persist Lab trace dispatch records

## [0.222.21] - 2026-06-08

### Changed
- Add agent-task provider auth ownership

### Fixed
- require canonical trace evidence by default
- allow managed parent-relative deploy paths

## [0.222.20] - 2026-06-08

### Fixed
- Fix Lab rig dependency root mapping
- tighten rig runner diagnostics
- tighten agent-task runner cook lifecycle

## [0.222.19] - 2026-06-08

### Changed
- Migrate agent task gates to normalized results
- Add normalized gate result primitive
- Plan local-only lab routing for scoped hot commands

### Fixed
- preserve release CI env in test gates
- normalize validation dependency lifecycle ids
- include tempfile in runtime dependencies
- isolate validation dependency lifecycle
- rewrite agent task cwd for lab offload
- allow agent task dispatch lab runner

## [0.222.18] - 2026-06-08

### Changed
- Manage lab validation dependency lifecycle
- Block stale lab dependency bypasses

## [0.222.17] - 2026-06-08

### Changed
- Fail closed for bench validation dependencies

## [0.222.16] - 2026-06-08

### Changed
- Gate bench dependency hygiene

## [0.222.15] - 2026-06-08

### Changed
- support private agent-task completion gates
- enable differential audit gating

### Fixed
- publish prepared release tags

## [0.222.14] - 2026-06-08

### Changed
- Guard force-hot local Lab bypass
- project fleet exec into core plans
- remove built-in promotion workspace backend
- refactor agent task promotion workspace seam

## [0.222.13] - 2026-06-07

### Changed
- reuse gate log tail helper
- add agent task gate feedback loop

## [0.222.12] - 2026-06-07

### Changed
- Nest agent-task review helpers
- Use shared agent-task PR evidence args
- Extract agent-task review command helpers
- Extract agent-task PR body rendering
- Group agent-task PR evidence fields
- Add agent-task PR finalization plumbing

## [0.222.11] - 2026-06-07

### Changed
- Clean up gate evidence import
- Extract agent-task gate reporting module
- Add deterministic agent-task gate evidence

## [0.222.10] - 2026-06-07

### Changed
- Wire tunnel tests to changed-scope filter
- Match tunnel test module to changed-scope filter
- Keep service tunnel backend audit-clean
- Harden agent-task patch promotion
- Add provider-neutral service tunnel backend

## [0.222.9] - 2026-06-07

### Changed
- Refine preview lifecycle artifact metadata
- Harden managed preview artifact contract
- Use neutral core audit examples
- Add managed service preview artifacts
- Add comparison preview links

## [0.222.8] - 2026-06-07

### Changed
- Add agent-task async handle lifecycle surfaces
- Add durable agent-task cancellation
- Add generic agent task fanout primitive
- Add agent-task review workflow
- Add browser origin evidence for previews

## [0.222.7] - 2026-06-07

### Changed
- Replace dispatch workspace handling
- Remove agent-task dispatch transport routing

## [0.222.6] - 2026-06-07

### Changed
- Add managed service tunnel lifecycle

## [0.222.5] - 2026-06-07

### Changed
- Move runner snapshot excludes to policy
- add runner snapshot excludes
- Expose lab offload settings diagnostics
- Generalize remote execution preflight audit
- add trace A/B browser proof reports
- split runner doctor tests
- format rig expansion test
- split deploy effect version checks

### Fixed
- Fix lab offload rig refresh for trace commands
- fix runner snapshot tsbuild metadata
- fix git stdin handling
- fix extension script stdin handling
- fix trace browser proof CI drift
- restore main release gates
- scope trace lab runner tool inference
- skip primary rig dependency materialization
- map rig dependencies to lab workspace
- expand rig dependency roots for lab
- execute daemon jobs without runner config
- pass runner snapshot to daemon exec
- prevent recursive lab offload routing
- expand package root in rig specs
- surface lab daemon exec failures
- derive deploy status from applied effect
- require opt-in for lab fallback
- improve runner exec path diagnostics
- speed up facade audit detector
- terminate cancelled runner exec process trees
- preflight runner command dependencies

## [0.222.4] - 2026-06-07

### Changed
- own browser evidence schemas

### Fixed
- Fix browser evidence audit field grouping

## [0.222.3] - 2026-06-06

### Changed
- preserve typed lint settings

## [0.222.2] - 2026-06-06

### Changed
- reuse runner path normalization helper
- split runner extension parity helpers
- route runner exec through typed process primitive

## [0.222.1] - 2026-06-06

### Changed
- Converge bench artifacts with observation records
- centralize lint and audit workflow persistence

### Fixed
- route private runner source materialization through controller
- remove unused observed workflow helper
- Fix trace timeout cleanup evidence
- Fix core runner sidecar contracts

## [0.222.0] - 2026-06-06

### Added
- add trace public preview lifecycle

### Changed
- type issue reconcile plan actions
- keep trace public preview audit clean

## [0.221.2] - 2026-06-06

### Changed
- Define provider-neutral fanout boundary
- expect default resource namespace
- keep trace resource lease test scoped

### Fixed
- fix agent task executor adapter seam
- enforce trace rig resource leases

## [0.221.1] - 2026-06-06

### Fixed
- fix trace codebox artifact diagnostics

## [0.221.0] - 2026-06-06

### Added
- add agent task dispatch command
- add source policy audit primitive

### Changed
- refresh release lockfile fixture baseline
- Expose rig run artifact indexes
- Add browser evidence comparison report
- Keep test manifest filter config focused
- Wire trace workload invocation requirements
- Move test filter mapping into extension metadata
- Serialize observation store migrations
- Fail fast on noninteractive hot runs
- Allow audit baselines through lab offload
- Remove retired core agnostic baseline helpers
- Fail missing agent task output dependencies
- Harden test observation isolation
- Preserve agent task outcome outputs
- Deduplicate GitHub release repair guidance
- Split trace audit modules
- Update trace evidence report fixtures
- Refuse non-canonical trace toolchains
- Move bench compare tests beside implementation
- Keep trace runtime asset provenance generic
- Add trace toolchain provenance
- Add trace workload dependency preflight
- Add persisted bench comparison context
- Add audit baseline refresh command
- allow manual PR quality runs
- align dispatch module command shape
- split agent task dispatch command
- deduplicate dispatch task parsing
- Refresh trace artifact audit baseline
- Refresh trace matrix audit baseline
- centralize product identity literals
- add execution contract surface
- add trace scenario matrix runner
- refresh agnostic source policy baseline
- Refine bench phase event parsing
- add bench phase event persistence

### Fixed
- allow release prepare lockfile updates
- make release quality blocking configurable
- Fix Cargo test filter passthrough
- Fix bench parsing for extension sample metrics
- Fix small audit cleanup findings
- Fix release repair gate
- Fix GitHub release host proxy config
- Fix core agnostic baseline gate
- Fix release repair guidance
- Fix tagged deploy checkout restoration
- Fix release dirty phase attribution
- stabilize changed-scope guard checks
- Fix canonical trace refusal dependencies
- Fix core agnostic trace provenance fixture
- Fix canonical trace provenance fields
- Fix trace audit structure
- Fix trace preflight CI regressions
- preserve trace artifact directory evidence
- record declared trace artifacts once
- Fix trace observation artifact handling
- deduplicate audit config exclusions
- align dispatch run signature
- Fix trace evidence audit baseline
- Fix trace evidence audit findings
- Fix trace compare audit config merge
- Fix trace evidence audit config merge
- Fix trace artifact audit config merge
- Fix trace matrix audit config merge
- Fix trace evidence markdown build
- refresh runner audit baseline
- keep worktree metadata paths audit-clean
- split runner dependency materialization
- add scoped audit baseline sections
- route test audit detectors through descriptors
- clean runner materialization boundary terms
- keep trace aggregation audit-clean
- move namespace grammar defaults into profiles
- harden deploy version and status papercuts
- preserve nested trace artifacts
- materialize rig dependencies for Lab offload
- add trace baseline candidate compare
- render trace evidence reports
- enrich trace run aggregation
- Fix trace nested artifact preservation
- skip stale source baseline checks in changed scope
- Fix bench phase audit drift
- route agnostic baselines through audit policy
- run audit detectors through descriptors
- configure test wiring policy
- keep contract grammar defaults language neutral
- keep fleet check useful when live checks fail

## [0.220.3] - 2026-06-04

### Fixed
- fix deploy debris and pull drift warnings
- fix agent task output dag phases
- fix deploy archive extraction hints

## [0.220.2] - 2026-06-03

### Fixed
- fix stale lab runner daemon offload

## [0.220.1] - 2026-06-03

### Changed
- add agent-task queued run worker
- add component task worktrees
- support resolved component worktree agent tasks

### Fixed
- fix worktree audit findings
- fix agent-task promote source resolution
- fix relative deploy path roots

## [0.220.0] - 2026-06-03

### Added
- feat(agent-task): add deterministic smoke fixture

### Changed
- update audit baseline
- refresh runner lab agnostic baseline
- simplify lab route result
- preserve lab runner preflight after split
- simplify source grammar fixture
- isolate audit fixtures from user home
- refactor lab runner preparation tests
- split lab argv rewrite coverage
- keep timing spans core agnostic
- allow contextual artifact metadata fields
- drop fixed artifact portability baseline
- split lab offload helpers into modules
- refactor lab offload CLI routing
- test audit scoring behavior
- materialize linked shared scripts
- preflight stale lab sessions
- record detector timing spans
- test audit shared call floor behavior
- share source snapshot with structural detector
- optimize parallel implementation scoring
- move fingerprints into analysis context
- expose artifact portability scan cost
- run structural detector from snapshot
- install monorepo shared scripts
- isolate agent task command home
- keep generated artifact cleanup core agnostic
- agent-task: reject empty patch artifacts
- agent-task: reject empty timeout patches
- clean generated build artifacts

### Fixed
- reconcile core agnostic baseline count
- fix audit baseline artifact fingerprints
- keep Lab mutation offloads local without return support
- fix lab offload passthrough sentinel after split
- count artifact metadata candidates
- fix route result naming
- scope lab plan kind import to tests
- fix lint refactor dirty-file reporting
- fix lab offload passthrough sentinel
- fix agent task lifecycle audit drift
- fix output format footgun
- fix main quality gate regressions
- fix timeout artifact classification
- fix(agent-task): reconcile terminal status
- fix agent-task run-plan durable status
- fix release tag preflight ordering

## [0.219.1] - 2026-06-03

### Changed
- keep direct autofix commits without PRs
- disable release autofix PRs

## [0.219.0] - 2026-06-03

### Added
- support build artifact inputs
- summarize named spans in reports

### Changed
- trim release package component env assertion
- parallelize release quality gates
- refresh agnostic release baselines
- refactor(agent-task): extract timeout artifact discovery
- split daemon health classifier
- move lab bundle regression out of command file
- make deploy artifact zip fixtures hermetic
- keep reconciliation coverage compact
- isolate lab patch apply
- expand shared runtime helpers
- cover packaged stack preservation
- isolate lab validation dependency sync

### Fixed
- reject invalid release zip downloads
- fix release action component env
- fix(agent-task): let providers serialize timeout artifacts
- dedupe auth publish skip
- recover publish auth gaps
- fix(agent-task): satisfy lifecycle audit gates
- collect package artifacts from all providers
- fix(agent-task): recover stale submitted runs
- clean generated build artifacts
- derive github token for wordpress publish
- deduplicate artifact preflight failures
- create missing zip artifacts
- keep agnostic guard fixtures neutral
- reuse temp names for snapshots
- make self command prefix repo-owned
- decouple tests from node fixture
- guard concrete extension ids
- isolate lab snapshot workspaces
- flatten nested artifacts portably
- make source snapshot tests deterministic
- remove reverse broker listener startup race
- run Homeboy self PRs with candidate binary
- link generated notes to changelog
- fall back from stale lab daemon
- remap conflicting lab bundle run ids
- accept extension override for source runs
- stop duplicating generated release notes
- fix(agent-task): preserve timeout artifacts
- diagnose stale linked rig sources
- reconcile interrupted run metadata
- fix(agent-task): resolve declared secret env before dispatch
- avoid report audit drift
- apply lab write refactor patches
- type archive install manifest policy
- export bash preflight runtime helper
- declare structured sidecar producers
- add core test result adapters
- centralize lab workspace labels
- offload settings matrix runs to lab
- sync lab validation dependencies
- ship lab dependency workspaces
- merge explicit audit extension rules

## [0.218.0] - 2026-06-02

### Added
- feat(agent-task): run submitted lifecycle records

### Changed
- refactor(agent-task): keep lifecycle store path generic
- refactor(agent-task): split lifecycle persistence helpers

## [0.217.0] - 2026-06-02

### Added
- feat(agent-task): add durable lifecycle surfaces
- feat(agent-task): promote patch artifacts into worktrees
- preserve generic preview metadata
- feat(agent-task): add resource-aware fanout scheduling
- add settings matrix runner

### Changed
- refactor(agent-task): split scheduler plan types

### Fixed
- fix(agent-task): simplify lifecycle artifact collection
- keep command path fixtures core agnostic
- keep command path toolchain agnostic
- keep matrix args out of command root
- keep PATH helpers out of ssh client
- pass reference paths through workflow inputs
- model component selection as a plan
- reuse target resolution for local context
- preserve execution component overrides
- normalize lab command PATH
- refresh installed sources by package
- use GitHub generated release notes

## [0.216.2] - 2026-06-01

### Fixed
- fail zero-finding producer errors

## [0.216.1] - 2026-06-01

### Changed
- apply rustfmt

### Fixed
- keep structural complexity review-only
- refresh broken installed symlinks
- prevent plugin dir double-nesting + correct extract-command placeholder hint
- pass agent task provider config env
- route nested extension settings

## [0.216.0] - 2026-06-01

### Added
- dispatch extension agent task providers
- add bench matrix fanout command surface

### Fixed
- keep agent task provider helpers internal

## [0.215.2] - 2026-06-01

### Fixed
- import GitHub Actions artifacts by run id

## [0.215.1] - 2026-06-01

### Changed
- prove agent task matrix scheduler fanout

### Fixed
- render deploy artifact templates

## [0.215.0] - 2026-06-01

### Added
- add bounded sandbox tool API
- add agent task backpressure policy
- add agent task matrix fanout plan
- reconcile aggregate agent task outcomes
- add core agent task scheduler
- define agent task executor adapter
- add agent task workflow evidence

### Changed
- split agent task matrix module
- mark archive guard as validation
- guard deploy archive semantics

### Fixed
- reconcile agent task matrix merge
- keep archive verification selectors generic
- update outcome reconciliation after scheduler merge
- verify packaged plugin header files

## [0.214.0] - 2026-05-31

### Added
- add generic agent task schemas

### Fixed
- detect packaged plugin remote versions
- fence ssh runner exec as diagnostic

## [0.213.10] - 2026-05-31

### Changed
- genericize test coverage fixtures
- refresh detector agnostic baseline
- type observation run provenance

### Fixed
- clear observation context audit drift

## [0.213.9] - 2026-05-31

### Fixed
- flag stale deploy source checkouts
- type portable component config ownership

## [0.213.8] - 2026-05-31

### Changed
- guard core against Homeboy-domain leaks
- split test coverage behavior regressions
- split release executor helpers
- add change artifact apply contract
- document planned change execution contracts
- route review through plan executor
- reuse generic requested detector language parsing

### Fixed
- require canonical runner response envelopes
- keep split detector tests selectable
- keep execution mode helpers internal

## [0.213.7] - 2026-05-31

### Changed
- extract release package preflight
- centralize observation metadata finishing

### Fixed
- preflight release packaging before mutation
- clarify structured sidecar manifest contract

## [0.213.6] - 2026-05-31

### Fixed
- include audit findings in review artifacts
- scope targeted deploy component validation

## [0.213.5] - 2026-05-31

### Changed
- centralize finding and plan payload adapters

## [0.213.4] - 2026-05-31

### Changed
- remove lint finding pass-through adapter

## [0.213.3] - 2026-05-31

### Changed
- remove residual lint finding adapter
- remove legacy finding readers
- isolate runtime cleanup fixture
- split structural audit records
- keep bench budget fixtures generic
- refresh detector agnostic baseline

### Fixed
- retry transient refactor script spawn failures
- move lab offload extension parity into runner exec

## [0.213.2] - 2026-05-31

### Changed
- remove no-op lint finding adapter
- keep lint sidecar branch fixtures generic
- stop serializing legacy audit finding payload
- narrow annotation sidecar finding adapter
- extract refactor script spawn failure
- remove budget finding compatibility DTO

### Fixed
- normalize lint sidecar findings
- bound remaining output detail reporting
- hide runtime temp root helper

## [0.213.1] - 2026-05-31

### Fixed
- clear bench finding audit drift
- keep review artifact extraction focused
- normalize bench budget findings
- consume normalized review findings

## [0.213.0] - 2026-05-31

### Added
- add artifact cleanup command

### Changed
- route deps stack constraint test through integration target
- normalize audit findings output
- share plan execution loop

### Fixed
- add core artifact manifest substrate
- summarize lint producers in phase output
- avoid artifact path doc references
- pass stack dependency constraints through providers
- add core redaction substrate
- bound command output capture
- remove vacuous core agnostic tests
- remove legacy alias shims

## [0.212.0] - 2026-05-30

### Added
- split apply and publish contracts

### Changed
- use HomeboyFinding for test failures

### Fixed
- honor standalone deploy config fallbacks
- prefer named component worktrees
- isolate runtime env tests

## [0.211.0] - 2026-05-30

### Added
- add declarative rig file guards

### Fixed
- keep rig primitive checks generic

## [0.210.1] - 2026-05-30

### Fixed
- clarify lint changed-since help
- resolve registered worktrees from cwd
- reject unsafe lint autofix signature changes

## [0.210.0] - 2026-05-30

### Added
- add generic execution contracts

## [0.209.0] - 2026-05-30

### Added
- normalize runs finding outputs

## [0.208.0] - 2026-05-30

### Added
- add npm dependency provider

### Changed
- keep npm dependency provider isolated

### Fixed
- align npm provider with dependency update options
- keep npm provider tests on current stack edge shape

## [0.207.0] - 2026-05-30

### Added
- expose lint producer evidence

### Changed
- refresh core agnostic baseline

### Fixed
- align dependency update rebase defaults
- refresh dependencies after deps updates

## [0.206.0] - 2026-05-30

### Added
- expose invocation context JSON
- clarify structured sidecar manifest contract
- add typed sidecar writer dispatch
- add archive install deploy policy
- route changed tests from manifest config
- add shared runner prelude helper
- add shell bench scenario writer
- add read-only refs command

### Changed
- Preflight runner extension parity
- keep command surface guards current
- route dependency operations through provider seam

### Fixed
- split archive deploy manifest config
- avoid constant assertion clippy warning
- derive dependency stack edges from providers
- keep runtime helpers available without HOME
- allow extension deploy overrides for archives
- avoid routing source test modules directly
- add annotation sidecar writer helper
- narrow finding projection exports
- normalize test and budget findings

## [0.205.0] - 2026-05-30

### Added
- add shared Homeboy finding contract

### Fixed
- fail unverified registry publishes
- resolve finding contract audit drift

## [0.204.10] - 2026-05-30

### Changed
- keep build command fixtures core agnostic
- split lab rig materialization

### Fixed
- clear homeboy release blockers
- preserve rig declared path in bench snapshots
- reject unsupported component build_command
- preflight deploy artifacts before remote writes
- keep component set writes out of source config
- materialize rig benches for lab offload

## [0.204.9] - 2026-05-30

### Changed
- keep build fixtures domain agnostic

### Fixed
- prepare rig benches before timed workloads
- honor artifact build commands
- deploy released tag from release handoff

## [0.204.8] - 2026-05-29

### Fixed
- update project attachments on component path changes

## [0.204.7] - 2026-05-29

### Fixed
- batch observation finding inserts

## [0.204.6] - 2026-05-29

### Fixed
- honor explicit deploy build commands

## [0.204.5] - 2026-05-29

### Fixed
- capture audit-self subprocess memory

## [0.204.4] - 2026-05-29

### Fixed
- read persisted performance digest artifacts

## [0.204.3] - 2026-05-29

### Changed
- Accept runner-level bench evidence
- Expose target-adjacent deploy temp vars

### Fixed
- guard core-owned test fixture literals
- source cleanup artifacts from extensions
- move cargo target env into extensions
- share cargo targets across worktrees
- declare component cleanup artifacts

## [0.204.2] - 2026-05-29

### Changed
- split runner daemon refresh helpers
- Refresh stale runner daemons

### Fixed
- honor release script preflights

## [0.204.1] - 2026-05-29

### Fixed
- surface deploy source identity

## [0.204.0] - 2026-05-29

### Added
- add benchmark coverage and metric presets

## [0.203.0] - 2026-05-29

### Added
- add performance digest report

### Fixed
- promote output capture audit signal
- qualify runner metrics hash map

## [0.202.0] - 2026-05-29

### Added
- record runner process metrics
- render VPS broker deployment config

### Fixed
- use service-owned broker state paths

## [0.201.4] - 2026-05-29

### Fixed
- add reverse runner worker

## [0.201.3] - 2026-05-28

### Fixed
- route reverse runner exec through broker
- add reverse runner broker routes

## [0.201.2] - 2026-05-28

### Fixed
- stabilize lab offload metadata contract

## [0.201.1] - 2026-05-28

### Fixed
- move lab offload orchestration into core runner

## [0.201.0] - 2026-05-28

### Added
- declare lab command contracts

### Changed
- Add continuous loop archive sync triage

### Fixed
- keep lab capability planning out of main
- split lab command contract surface
- move lab capability planning into core runner
- preserve refactor source extension failures
- preserve Composer vendor in lab snapshots
- skip release artifacts for mutable deps

## [0.200.1] - 2026-05-28

### Changed
- Add benchmark evidence monitor
- Add private service tunnel declarations

### Fixed
- rebase reverse offload on tunnel substrate
- satisfy reverse runner audit gates
- support reverse runner hot offload selection
- correct dirty changed-since lab sync guidance
- redact runner env output

## [0.200.0] - 2026-05-28

### Added
- add runner trust policy
- add runtime sidecar writer helper

### Changed
- Add reverse runner job queue primitives
- Add reverse runner session substrate
- Require canonical extension manifest schema
- Require explicit portable component ids
- Remove legacy untagged output contracts
- Add issues reconcile-run command

### Fixed
- add id to release context test fixture
- require object rig workload specs
- trust homeboy for macos keychain items
- require canonical dynamic set inputs
- remove hidden compatibility flags
- require canonical cli argument forms
- remove legacy component manifest fields
- remove release positional bump shorthand
- remove standalone ssh runner compatibility
- preserve extension setup in runner snapshots

## [0.199.4] - 2026-05-27

### Fixed
- require directory project configs

## [0.199.3] - 2026-05-27

### Changed
- preflight runner extension parity
- guard detector implementation agnosticism
- test rig app update regeneration

### Fixed
- satisfy runner preflight gates
- restore core architecture guards
- pass formatter changed-file scope
- isolate remote artifact cleanup tests
- add homeboy artifact retention cleanup
- upgrade configured runners
- include git command diagnostics
- offload hot refactor runs to lab
- preserve parent-relative deploy paths
- preflight runner capabilities before remote exec
- prepare changed-since lab offload base
- spill large http egress bodies to artifacts
- audit artifact portability leaks
- prove runner artifact evidence paths
- detect unbounded detail output

## [0.199.2] - 2026-05-26

### Changed
- audit dry-run status contracts

## [0.199.1] - 2026-05-26

### Changed
- dedupe command descriptor shapes
- move observed workflow helper to utils
- anchor output contracts to public enums
- centralize command descriptor behavior
- Unify target resolution
- consolidate batch bulk output totals
- share observed quality workflow runner
- guard output variant contracts

### Fixed
- remove unused git root detector

## [0.199.0] - 2026-05-26

### Added
- generalize refactor source extension dispatch

### Changed
- Allow extension refactor source handlers

### Fixed
- split audit source filter helper
- scope extension refactor source dispatch

## [0.198.9] - 2026-05-26

### Changed
- extract bench run metadata helpers
- Reject changed-since Lab offload for snapshot workspaces
- extract extension execution helpers
- extract git operation helper modules
- extract config JSON helpers
- extract GitHub data contracts
- extract project file edit helpers
- extract defaults builtins
- split report failure digest helpers
- extract rig path helpers
- extract manifest config modules

### Fixed
- Fix runner doctor extension parity
- warn on runner doctor version skew
- clarify audit baseline summary counts
- make observation run imports idempotent

## [0.198.8] - 2026-05-26

### Changed
- Refactor runner offload preflight policy

## [0.198.7] - 2026-05-26

### Changed
- extract code audit execution plan
- Make artifact portability path policy configurable

## [0.198.6] - 2026-05-25

### Changed
- extract extension source metadata lifecycle
- extract release version target checks
- Refactor core fingerprint relationships
- extract grammar string scanner
- Refactor convention membership helpers
- extract test coverage symbol helpers
- Extract edit op import helpers
- extract runs bench helpers
- extract trace overlay lock command
- Extract trace aggregate test support

## [0.198.5] - 2026-05-25

### Changed
- Add output contract audit coverage
- Strengthen runner offload parity audit

## [0.198.4] - 2026-05-25

### Changed
- Document Lab offload support boundaries

## [0.198.3] - 2026-05-25

### Changed
- Record Lab offload provenance metadata

## [0.198.2] - 2026-05-25

### Changed
- Split bench report comparison helpers
- split duplication audit modules
- Split triage observation helpers

## [0.198.1] - 2026-05-25

### Changed
- extract decompose grouping planner
- split refactor source helpers
- extract GitHub PR comment helpers

## [0.198.0] - 2026-05-25

### Added
- auto-select default lab runner
- add Linux rig app launchers

### Changed
- Treat empty refactor transforms as success
- Cap refactor transform match details
- Add golden JSON contract fixtures for quality outputs
- remove unreferenced internal exports
- extract refactor source planning helpers
- add golden JSON command contracts
- extract triage watch helper

### Fixed
- auto-connect Lab runner before offload
- migrate legacy ssh runner configs
- align test coverage detector entry point
- gate Lab offload by runner capabilities
- bound self-check output capture
- Fix lab offload output path handling
- preflight lab runner test extensions
- persist observe artifacts cleanly
- report mirrored capture-patch artifacts
- write runner validation errors to output file

## [0.197.14] - 2026-05-25

### Changed
- cover http egress audit paths
- extract config JSON pointer helpers
- extract bench side-by-side report
- extract git operation output seam

### Fixed
- align docs with command help
- skip dry-run deploy plan for skipped releases
- include errored commands in failure digest

## [0.197.13] - 2026-05-24

### Changed
- extract observation store schema seam
- reject stale core agnostic baseline entries
- extract rename safety checks

### Fixed
- mark imported bundle artifacts metadata-only
- fail deploy when cleanup before extraction fails

## [0.197.12] - 2026-05-24

### Changed
- extract core fingerprint hashing
- extract github comment section helpers

## [0.197.11] - 2026-05-24

### Changed
- extract duplication suppression helpers
- extract refactor autofix commit helper

### Fixed
- surface broken extension symlinks
- trim refactor unreferenced exports
- reduce server connection duplicate block

## [0.197.10] - 2026-05-24

### Changed
- extract config roundtrip detector

### Fixed
- reduce release and rig duplicate blocks
- reduce duplicate audit slice G
- trim internal unreferenced exports

## [0.197.9] - 2026-05-24

### Fixed
- reduce local duplicate audit blocks

## [0.197.8] - 2026-05-24

### Fixed
- suppress macOS sidecars in lab snapshots
- sync lab offload target workspace

## [0.197.7] - 2026-05-24

### Fixed
- resolve runner doctor artifact root
- apply runner env to SSH probes

## [0.197.6] - 2026-05-24

### Changed
- reduce duplicate audit blocks

### Fixed
- hide lab runner flag from unsupported help
- Fix runner exec failure status
- project workflow payloads from plans
- align code audit detector conventions
- reduce core fingerprint duplicate blocks
- reduce codebase map duplicate blocks

## [0.197.5] - 2026-05-24

### Changed
- Derive stack sync preview from HomeboyPlan

## [0.197.4] - 2026-05-24

### Changed
- Simplify command output routing
- Extract shared source command plumbing

### Fixed
- reduce intra-method duplicate blocks
- derive audit detector selection from plan
- share rig json config loaders
- derive trace run identity from plans
- back release plan compatibility with HomeboyPlan

## [0.197.3] - 2026-05-24

### Changed
- Make SSH runners server capabilities

### Fixed
- block release planning on orphaned tags

## [0.197.2] - 2026-05-22

### Changed
- ratchet core agnostic baseline

### Fixed
- split code audit detectors

## [0.197.1] - 2026-05-21

### Fixed
- detect public registry metadata exposure

## [0.197.0] - 2026-05-21

### Added
- detect config roundtrip key asymmetry
- detect write-only config keys
- detect mutating resource access gaps

### Changed
- Warn on request redirect validation gaps

## [0.196.0] - 2026-05-21

### Added
- add correlated requested detector rules
- detect scoped proxy audit drift

### Fixed
- explain divergent release tag recovery

## [0.195.1] - 2026-05-21

### Fixed
- scope lint autofix to reported files

## [0.195.0] - 2026-05-21

### Added
- add CI context to command outputs

## [0.194.0] - 2026-05-20

### Added
- run bench CI profiles

## [0.193.0] - 2026-05-20

### Added
- run CI jobs through lint and test

## [0.192.0] - 2026-05-20

### Added
- run CI profiles during review

### Fixed
- clean deploy build artifacts

## [0.191.0] - 2026-05-20

### Added
- run declared CI jobs

### Fixed
- fail changed-since validation on stale deps

## [0.190.0] - 2026-05-20

### Added
- add ci profile listing
- add http egress probe
- add triage watch mode
- add named trace profiles

### Changed
- Persist component local path updates

### Fixed
- keep CI discovery core agnostic

## [0.189.0] - 2026-05-20

### Added
- support systemd trace attachments
- support explicit rename variants

## [0.188.15] - 2026-05-20

### Fixed
- let homeboy own release creation

## [0.188.14] - 2026-05-20

### Changed
- split JSON output dispatch
- plan command response execution

### Fixed
- render staged artifact in deploy verification

## [0.188.13] - 2026-05-20

### Changed
- decouple artifact output from response mode
- move output artifact execution into commands

## [0.188.12] - 2026-05-20

### Changed
- move raw execution into commands

## [0.188.11] - 2026-05-20

### Changed
- share raw output errors

## [0.188.10] - 2026-05-20

### Changed
- move response policy into commands

## [0.188.9] - 2026-05-19

### Changed
- move response execution into commands
- move json dispatch into commands
- move raw output routing into commands
- move output artifact handling into commands

### Fixed
- pin version override fixture pattern
- isolate runtime temp env
- normalize parent-relative remote paths
- push explicit release refs
- verify override installs before cleanup

## [0.188.8] - 2026-05-19

### Changed
- share code audit line lookup
- reuse rig test support helpers

### Fixed
- exclude artifacts from crate package

## [0.188.7] - 2026-05-19

### Changed
- reuse path segment sanitizer
- share process group liveness helper

## [0.188.6] - 2026-05-19

### Changed
- reuse process liveness checks

## [0.188.5] - 2026-05-19

### Changed
- share process liveness helper

## [0.188.4] - 2026-05-19

### Fixed
- publish crates through release pipeline

## [0.188.3] - 2026-05-19

### Fixed
- default triage to personal workload

## [0.188.2] - 2026-05-19

### Changed
- cover scope resolver helpers
- route component scopes through shared resolver

## [0.188.1] - 2026-05-19

### Fixed
- skip head artifact release worktree planning

## [0.188.0] - 2026-05-18

### Added
- add compiler warning extension contracts

## [0.187.4] - 2026-05-18

### Changed
- Refactor extension module boundaries
- reuse daemon pid helper

### Fixed
- allow head release artifacts in worktree
- add runner artifact cleanup

## [0.187.3] - 2026-05-18

### Changed
- reuse git short revision helper
- flatten release version module

### Fixed
- allow head release from detached tags

## [0.187.2] - 2026-05-18

### Fixed
- install extensions before release finish
- allow project component remote path overrides

## [0.187.1] - 2026-05-18

### Changed
- narrow wildcard module surfaces

### Fixed
- select homeboy binary in release finish

## [0.187.0] - 2026-05-18

### Added
- finish pipeline from tagged head
- attach state.artifacts to github.release output

### Changed
- make git reexports explicit
- make changelog reexports explicit
- report core agnostic baseline debt
- make version reexports explicit
- make server reexports explicit
- require explicit core paths
- guard core command boundary
- decouple HTTP analysis jobs from commands

### Fixed
- skip package during self-release prepare
- fail release command on failed steps
- exclude homeboy build artifacts from scans
- include dirty files in test drift diffs
- keep release diagnostics extension agnostic
- guard runner doctor Unix probes

## [0.186.12] - 2026-05-18

### Changed
- add trace span record builder

### Fixed
- support GitHub Enterprise release remotes

## [0.186.11] - 2026-05-18

### Changed
- add trace run record builder

## [0.186.10] - 2026-05-18

### Changed
- reuse observation test run builders
- reuse observation fixture builder

## [0.186.9] - 2026-05-18

### Changed
- reuse observation run builder

## [0.186.8] - 2026-05-18

### Changed
- add observation run builder

## [0.186.7] - 2026-05-17

### Changed
- add plan values builder

## [0.186.6] - 2026-05-17

### Changed
- reuse remaining plan step inputs

## [0.186.5] - 2026-05-17

### Changed
- reuse decompose plan step inputs
- reuse issue plan step inputs
- reuse dependency stack step inputs

## [0.186.4] - 2026-05-17

### Changed
- reuse stack sync step inputs

## [0.186.3] - 2026-05-17

### Changed
- reuse quality plan step helpers

## [0.186.2] - 2026-05-17

### Changed
- centralize scope command names

## [0.186.1] - 2026-05-17

### Changed
- reuse plan builders in trace
- Capture Lab runner fix patches

## [0.186.0] - 2026-05-17

### Added
- apply lab patches locally

## [0.185.0] - 2026-05-16

### Added
- offload hot commands to lab runners
- sync runner workspaces
- record runner source snapshots
- execute commands on runners
- add plan construction helpers

### Changed
- reuse plan step builders
- detect direct aggregate construction

### Fixed
- mirror runner evidence into local runs
- honor head deploys for release artifacts

## [0.184.0] - 2026-05-16

### Added
- bootstrap runner daemon over SSH tunnel

## [0.183.1] - 2026-05-16

### Changed
- Persist daemon job state

## [0.183.0] - 2026-05-16

### Added
- add runner doctor diagnostics

### Changed
- Expose daemon artifact retrieval endpoints

## [0.182.0] - 2026-05-16

### Added
- add runner registry

## [0.181.6] - 2026-05-15

### Fixed
- enforce deploy path root resolution

## [0.181.5] - 2026-05-15

### Changed
- finish generic audit and trace plans

## [0.181.4] - 2026-05-15

### Changed
- move workflow plans onto generic plan substrate

## [0.181.3] - 2026-05-15

### Changed
- derive release plan metadata from generic plan
- centralize component plan construction

## [0.181.2] - 2026-05-15

### Changed
- make release plan access explicit
- use generic plan steps in release
- align file read coverage with audit conventions
- satisfy project pin audit checks

### Fixed
- include file size in file read output
- add atomic project pin updates

## [0.181.1] - 2026-05-15

### Changed
- drive review with quality plan

## [0.181.0] - 2026-05-15

### Added
- add file mkdir command

### Changed
- extract quality plan substrate

### Fixed
- keep file mkdir audit-clean

## [0.180.1] - 2026-05-14

### Changed
- drive release plans with generic substrate

## [0.180.0] - 2026-05-14

### Added
- introduce generic plan substrate

## [0.179.10] - 2026-05-14

### Changed
- Resolve deploy paths through project roots

## [0.179.9] - 2026-05-14

### Changed
- extract release execution orchestrator

## [0.179.8] - 2026-05-14

### Changed
- extract release planner

## [0.179.7] - 2026-05-14

### Changed
- extract release context loading

## [0.179.6] - 2026-05-14

### Changed
- Add generic HTTP auth profiles

## [0.179.5] - 2026-05-14

### Changed
- move release changelog bootstrap policy

## [0.179.4] - 2026-05-14

### Changed
- extract release git preflight policy

## [0.179.3] - 2026-05-13

### Changed
- extract release quality preflight policy

### Fixed
- enable native macOS keychain backend

## [0.179.2] - 2026-05-13

### Changed
- move release worktree preflight policy

### Fixed
- accept audit extension override

## [0.179.1] - 2026-05-13

### Changed
- extract shared scope model

## [0.179.0] - 2026-05-13

### Added
- add dependency stack propagation
- restore keychain API auth variables

### Changed
- split dependency stack helpers
- extract release working tree planning
- cover keychain auth helpers
- extract release changelog planning

## [0.178.1] - 2026-05-13

### Changed
- extract release semver planning

## [0.178.0] - 2026-05-13

### Added
- support proxied form API requests

### Changed
- cover API client request helpers
- extract release planning skip policy

## [0.177.0] - 2026-05-13

### Added
- execute release bump policy preflight

### Changed
- move release skip gates into plan

## [0.176.1] - 2026-05-13

### Changed
- split linked extension update metadata

### Fixed
- update linked extensions from default branch

## [0.176.0] - 2026-05-13

### Added
- execute release preflights before planning

## [0.175.0] - 2026-05-13

### Added
- execute quality release preflights
- execute remote sync release preflight

### Fixed
- honor project CLI path for CLI tools

## [0.174.1] - 2026-05-13

### Fixed
- accept key=value set paths

## [0.174.0] - 2026-05-12

### Added
- execute working tree release preflight
- support push auth overrides

### Fixed
- Fix server connect false failure for per-command SSH
- derive passthrough flags from clap metadata

## [0.173.0] - 2026-05-12

### Added
- execute default branch release preflight
- execute release changelog finalization

### Changed
- Support pinned extension installs

### Fixed
- surface unresolved triage targets

## [0.172.0] - 2026-05-12

### Added
- expose release changelog contract
- expose release quality plan steps

### Fixed
- keep autofix inside changed scope

## [0.171.0] - 2026-05-12

### Added
- expose release bump policy plans
- plan release command preflights
- include recovery release plans

### Fixed
- Fix lint changed-file ergonomics
- mark missing phpunit discovery as skipped
- suggest declared extension for unknown override

## [0.170.0] - 2026-05-12

### Added
- return executed release plans

### Fixed
- wire nested audit coverage tests
- dedupe derived literal sites

## [0.169.0] - 2026-05-12

### Added
- support requested detector context exclusions
- support dead guard comment exemptions
- include major release gate plans
- include no-releasable release plans

### Fixed
- discount corpus-common call scaffolding
- exclude generic helper suffixes from leaf naming
- skip typeless files for typed conventions
- limit vacuous mapping checks to comments

## [0.168.0] - 2026-05-12

### Added
- execute release deploy from plan

### Changed
- Standardize bench budget findings

### Fixed
- scope rename duplicate identifier warnings

## [0.167.0] - 2026-05-12

### Added
- add managed SSH server sessions

### Fixed
- scope rename duplicate identifier warnings

## [0.166.0] - 2026-05-12

### Added
- dispatch release execution from plan steps
- add bench scenario span timelines
- expose release preflight plan steps

### Changed
- share observation timeline span primitives

## [0.165.2] - 2026-05-12

### Changed
- Reduce audit false-positive noise

## [0.165.1] - 2026-05-11

### Changed
- use reusable Homeboy workflow

## [0.165.0] - 2026-05-11

### Added
- configure observation artifact root

### Fixed
- keep path helpers internal
- render issue fallbacks from native outputs

## [0.164.1] - 2026-05-11

### Fixed
- target releases at tag commits
- recover releases from existing tags

## [0.164.0] - 2026-05-11

### Added
- add PR policy primitives
- expose daemon run findings

### Changed
- cover PR policy primitives
- satisfy audit coverage for run history API
- align source resolver coverage

### Fixed
- detect import references in Rust attributes
- fail git steps with unresolved conflicts
- include dirty files in changed-since scopes
- honor filtered findings in exit status
- ignore namespace-only import references
- keep namespace usage check agnostic
- share rig stack test fixture
- keep source fallback hint agnostic
- resolve source checkout from cwd

## [0.163.2] - 2026-05-09

### Fixed
- include upstream prs for forks

## [0.163.1] - 2026-05-08

### Fixed
- ignore unknown merge-state flaps

## [0.163.0] - 2026-05-08

### Added
- compare observation snapshots

### Fixed
- avoid repeated comparison key fields

## [0.162.0] - 2026-05-08

### Added
- record comment activity observations

### Changed
- update schema count expectations

### Fixed
- keep triage item store APIs internal
- reuse PR signal record fields

## [0.161.0] - 2026-05-08

### Added
- add extension prepare step

### Changed
- align summary helper test names
- cover split pipeline helpers
- split prepare helpers from pipeline

## [0.160.1] - 2026-05-07

### Changed
- format validation context regression test

### Fixed
- keep git status refresh docs ecosystem agnostic
- surface dirty file list and refresh stale git index before working-tree check

## [0.160.0] - 2026-05-07

### Added
- support --path for ad-hoc observation of unregistered systems

### Fixed
- record effective component path on bench output (#2362)

## [0.159.0] - 2026-05-07

### Added
- persist resource policy context with run metadata

## [0.158.2] - 2026-05-07

### Changed
- GH Actions artifact ingestor + generic corpus primitives

## [0.158.1] - 2026-05-07

### Fixed
- verify active binary after upgrade

## [0.158.0] - 2026-05-06

### Added
- extension-supplied trivial/plumbing call lists for parallel-implementation detector
- expose computed drift_files for autofix consumers

### Changed
- move repeated enum dispatch onto impl methods
- refactor(update-check): share cache primitives between cli and extension update checks
- unify recursive directory copy helpers
- extract shared files_match helper

### Fixed
- remove Homeboy-specific core smell detectors
- stabilize intra-method duplicate findings
- remove core ecosystem wording leaks
- move framework command scopes into extension config
- expect persisted run artifact paths
- remove deploy planning duplicate error block
- body-shape gate for parallel-implementation detector
- scope command_output_policy out of WP-CLI consumers
- store rig trace baselines outside component checkouts
- resolve HEAD version paths against git toplevel for monorepo components (#2327)
- always pgid+cleanup local command spawns
- preserve invocation artifacts before cleanup
- persist bench workload artifacts
- persist bench observation artifacts

## [0.157.1] - 2026-05-05

### Changed
- keep audit convention tag changes clean

### Fixed
- meet sockaddr_un budget with /tmp anchor and STATE_DIR leaf
- shorten runtime path to fit sockaddr_un budget
- separate audit conventions with opaque tags

## [0.157.0] - 2026-05-05

### Added
- enqueue analysis HTTP jobs
- add invocation isolation primitives
- expose daemon job inspection routes

### Changed
- satisfy invocation audit coverage

### Fixed
- include test quality in vacuous-only runs
- satisfy invocation cleanup audit
- recognize helper-backed test coverage
- track invocation child process ownership
- avoid vacuous test false positives
- avoid source build during release check
- remove review-only issue policy

## [0.156.2] - 2026-05-04

### Changed
- detect repeated enum dispatch contracts
- detect configurable core boundary leaks
- Detect repeated observation lifecycle scaffolding
- Add command output policy audit detector
- Share audit analysis for fixability planning
- Add extension setting plumbing audit detector
- detect parallel runner setup
- detect vacuous test wiring
- Refactor fingerprint variable metadata
- Validate component remote URLs
- Refactor command output policies
- enforce core-agnostic source boundary
- Centralize extension plumbing
- simplify review stage orchestration

### Fixed
- require stronger god-file audit signal
- require extensions for write validation and formatting
- move release ecosystem behavior to extension contracts
- generalize component runtime requirements
- make extension discovery metadata-driven
- parse bench force-hot after subcommand
- keep component registration pointers in sync

## [0.156.1] - 2026-05-04

### Fixed
- prevent orphan tags from dep-refresh release cascade (#2234)

## [0.156.0] - 2026-05-04

### Added
- accept --path to bypass component registry

## [0.155.2] - 2026-05-04

### Changed
- isolate rig lease coverage

### Fixed
- consume standard trace probes
- collect file watch events for fswatch attachments
- baseline temporal assertions
- clear artifact diagnostics audit drift
- address artifact diagnostics audit
- improve empty artifact path diagnostics
- lease rig resources during benchmark runs

## [0.155.1] - 2026-05-03

### Changed
- cover audit naming inflection helpers

### Fixed
- suppress low-value repeated data contracts
- filter parallel implementation plumbing
- close legacy review-only audit issues
- suppress orphaned test false positives
- suppress duplicate argument-tail noise
- accept behavior tests for file coverage
- identify implicit default baseline failures
- expand env tokens in exclusive resources

## [0.155.0] - 2026-05-03

### Added
- group compact summary findings

## [0.154.0] - 2026-05-03

### Added
- add temporal assertion shapes
- add standard probe library
- support fswatch attachments

### Changed
- cover weighted audit scoring
- cover aggregate percentile serialization

### Fixed
- ignore lifecycle dead guard contexts
- disambiguate repeated span events

## [0.153.0] - 2026-05-03

### Added
- expose observation run readers

### Changed
- Keep observation exports out of source tree
- Warn before hot resource commands

### Fixed
- include findings in observation bundles
- improve aggregate outlier report

## [0.152.0] - 2026-05-03

### Added
- emit process lifecycle deltas

### Fixed
- default to workspace view

## [0.151.1] - 2026-05-03

### Changed
- Expose read-only daemon API contract
- Guard lower release bump overrides

### Fixed
- fix lint autofix release-owned files
- update linked extensions on current branch
- reduce audit false positives
- summarize bench report artifacts

## [0.151.0] - 2026-05-03

### Added
- preserve bench scenario metadata

### Changed
- Add run metadata distribution reporting

## [0.150.0] - 2026-05-03

### Added
- support local attach targets

## [0.149.0] - 2026-05-03

### Added
- add trace probe substrate
- evaluate temporal assertions
- add generic shell trace runner

### Changed
- Support component self-hosted scripts

## [0.148.0] - 2026-05-03

### Added
- add passive observe command

## [0.147.0] - 2026-05-03

### Added
- add trace experiment guardrails

### Changed
- format trace rig exports
- keep trace guardrail modules audit-clean
- keep trace guardrail coverage focused

## [0.146.0] - 2026-05-02

### Added
- add trace experiment plans
- classify trace critical path spans

### Changed
- split trace experiment support
- keep trace classification audit-clean

### Fixed
- preserve trace aggregate fields after rebase

## [0.145.3] - 2026-05-02

### Fixed
- interleave trace compare variant runs

## [0.145.2] - 2026-05-02

### Changed
- split trace compare variant coverage

### Fixed
- target compare variants in multi-component rigs

## [0.145.1] - 2026-05-02

### Fixed
- allow named trace compare variants

## [0.145.0] - 2026-05-02

### Added
- support multi-component trace variants

### Changed
- cover trace overlay module

### Fixed
- keep trace tests on main
- refresh trace variant rebase
- keep trace variants audit clean
- adapt trace variants to latest main

## [0.144.0] - 2026-05-02

### Added
- compare observation run metrics
- add trace variant matrix runs
- add trace compare-variant experiment runner

### Changed
- split trace matrix helpers
- align trace coverage with main
- cover trace overlay markdown
- Support rig-declared bench metric gates

### Fixed
- satisfy audit for runs compare
- integrate trace matrix after rebase
- refresh trace compare-variant against main
- clear trace audit drift
- share component normalizer flags
- avoid trace normalizer audit duplicate
- integrate compare-variant with focused trace spans
- address trace compare-variant audit findings

## [0.143.1] - 2026-05-02

### Changed
- Bundle trace compare experiment artifacts
- support named variants in rig configuration
- Add latest observation query helpers

### Fixed
- address trace overlay audit follow-up
- satisfy trace overlay lock audit
- recover stale trace overlay locks

## [0.143.0] - 2026-05-02

### Added
- add trace focus span reporting
- add trace phase presets

### Changed
- cover extension source url manifest metadata
- Add extension repair workflow

### Fixed
- address trace audit findings
- surface persisted bench run history
- reconcile stale runs before listing
- clarify missing extension provider errors
- address audit findings for observations
- surface trace overlay touched files
- lock trace overlay runs per component
- persist audit findings in observations
- persist test observations as findings
- keep source metadata repair under audit threshold
- keep linked extension update audit clean
- satisfy linked extension upgrade audit
- group linked extension root updates
- keep source url repair in lifecycle
- repair extension source metadata
- Fix linked extension updates in feature worktrees
- show actionable audit findings in review comments
- refresh matching local rig installs
- support nested detail spans

## [0.142.1] - 2026-05-01

### Changed
- cover observation finding records

### Fixed
- prioritize compare deltas
- diagnose non-monotonic phase spans

## [0.142.0] - 2026-05-01

### Added
- add trace phase milestones
- unify finding sidecar mapping
- compare trace aggregate spans

### Changed
- avoid trace test helper duplication
- split trace command helpers

### Fixed
- accept trace summary envelopes in compare

## [0.141.2] - 2026-05-01

### Fixed
- resolve repeated trace span events

## [0.141.1] - 2026-05-01

### Changed
- isolate default baseline output coverage

### Fixed
- handle pathless bench artifacts in provider failures
- omit merge commits from generated changelogs
- surface default bench baseline expansion

## [0.141.0] - 2026-05-01

### Added
- support parallel rig bench comparisons
- surface bench URL artifacts

### Changed
- align bench diagnostic test naming
- cover URL artifact storage

### Fixed
- make bench diagnostics workload-owned
- handle pathless bench artifacts in reports

## [0.140.0] - 2026-05-01

### Added
- add side-by-side bench reports
- classify AI provider bench failures
- stream bench progress without stdout noise

### Changed
- Merge origin/main into classify-ai-provider-failures
- satisfy bench progress audit checks
- cover capability stderr progress path
- satisfy provider failure audit checks
- isolate runs reconciliation
- simplify capability output dispatch

### Fixed
- reconcile orphaned running runs

## [0.139.0] - 2026-05-01

### Added
- add observation pointers to review output
- feat(obs-store): persist lint findings

### Changed
- cover output helper methods

### Fixed
- fix(obs-store): satisfy lint findings audit

## [0.138.0] - 2026-05-01

### Added
- feat(obs-store): record audit and test command runs
- declare sidecar schema contracts

### Changed
- cover sidecar schema declarations

### Fixed
- preserve full output artifact with json summary
- avoid manifest audit churn
- fix(obs-store): satisfy audit for command observations

## [0.137.0] - 2026-05-01

### Added
- feat(obs-store): record review parent runs
- aggregate repeated span runs

### Fixed
- clean up trace runner process groups

## [0.136.1] - 2026-05-01

### Fixed
- tolerate tiny baseline deltas

## [0.136.0] - 2026-05-01

### Added
- feat(obs-store): add observation bundle export/import

## [0.135.0] - 2026-05-01

### Added
- feat(obs-store): add observation query CLI

## [0.134.0] - 2026-05-01

### Added
- persist observation runs

## [0.133.0] - 2026-05-01

### Added
- validate stack-backed component paths
- persist observation runs

## [0.132.0] - 2026-05-01

### Added
- feat(obs-store): add run and artifact records

## [0.131.0] - 2026-04-30

### Added
- feat(obs-store): add SQLite foundation

## [0.130.0] - 2026-04-30

### Added
- attribute extension child resources
- add span reports and baselines

## [0.129.0] - 2026-04-30

### Added
- add resource diagnostics
- write lint resource summaries

### Fixed
- expose json summary output

## [0.128.1] - 2026-04-30

### Fixed
- support path-only inspections

## [0.128.0] - 2026-04-30

### Added
- scope workload preflight checks

### Fixed
- update linked and extracted installs consistently

## [0.127.0] - 2026-04-30

### Added
- repair safe symlink drift

## [0.126.0] - 2026-04-30

### Added
- report symlink drift in status
- track materialized ownership state

### Fixed
- derive lease resources from rig spec

## [0.125.0] - 2026-04-30

### Added
- support rig-owned trace workloads

### Fixed
- avoid HOME-dependent test path
- allow path-only extension resolution

## [0.124.11] - 2026-04-30

### Fixed
- block non-advancing release tags

## [0.124.10] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.9] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.8] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.7] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.6] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.5] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.4] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.3] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.2] - 2026-04-30

### Fixed
- persist release checkout credentials
- clear release-blocking duplication drift
- fail git push step on push errors

## [0.124.1] - 2026-04-28

### Fixed
- remove named transform config support

## [0.124.0] - 2026-04-28

### Added
- enrich targeted issue reports
- render failure digests from command outputs

### Changed
- cover repeatable PR comment banners

### Fixed
- classify changed-since context findings
- suppress boundary DTO field-pattern noise
- close stale reconcile categories
- route changed WordPress files by runner

## [0.123.1] - 2026-04-28

### Fixed
- compact cross-rig summary output

## [0.123.0] - 2026-04-28

### Added
- support grouped metric output

### Fixed
- support reversed cross-rig order

## [0.122.0] - 2026-04-28

### Added
- add composer dependency workflow

## [0.121.1] - 2026-04-28

### Fixed
- scope convention outliers in changed audits
- honor rig scenario and iteration overrides

## [0.121.0] - 2026-04-28

### Added
- add package self-check commands

## [0.120.1] - 2026-04-28

### Fixed
- avoid linked source revision writes

## [0.120.0] - 2026-04-28

### Added
- emit machine-readable review artifact

### Fixed
- gate fixability computation

## [0.119.0] - 2026-04-28

### Added
- configure priority issue labels
- add rig-defined profiles

### Fixed
- flag dirty merge states for rebase

## [0.118.0] - 2026-04-28

### Added
- add warmup control
- include run metadata in results

### Fixed
- propagate scenario and run options to rig workloads

## [0.117.0] - 2026-04-27

### Added
- surface artifact index in reports
- add semantic metric gates

## [0.116.0] - 2026-04-27

### Added
- add scenario selector
- report active binary status
- summarize cross-rig variance

### Fixed
- surface cross-rig failure stderr
- isolate update-all package failures

## [0.115.0] - 2026-04-27

### Added
- install stack specs from packages
- add local job event model

### Fixed
- parse authenticated GitHub remotes

## [0.114.1] - 2026-04-27

### Fixed
- materialize legacy bench helpers

## [0.114.0] - 2026-04-27

### Added
- resolve test drift from metadata

### Fixed
- synthesize typed CLI placeholders
- list rig-declared workloads
- skip unrelated detector work for filtered runs
- scope Swift CLI argv synthesis

## [0.113.0] - 2026-04-27

### Added
- support manifest-driven auto flags
- extract stale CLI invocations from shell scripts
- support extension env detectors

### Changed
- keep install-for-component coverage in lifecycle
- isolate env-sensitive tests

### Fixed
- select behind-upstream components
- detect unwired nested Rust tests
- suppress generic repeated field pairs
- tune intra-method duplicate noise
- filter plumbing calls from parallel implementation scoring
- classify vacuous tests separately
- parse Rust parameter types correctly
- respect nested Rust import scopes
- derive Rust namespaces from file paths
- ignore CLI option docs in legacy comments
- tune structural count findings
- ignore external CLI invocations

## [0.112.0] - 2026-04-27

### Added
- resolve package-relative workloads
- publish shared runtime helpers
- delegate remote path inference to extensions
- guard active resource leases

### Changed
- keep command path coverage out of pipeline core

## [0.111.0] - 2026-04-27

### Added
- add read-only endpoint contract
- add local HTTP daemon MVP
- install configured component extensions
- add extension lifecycle step

### Fixed
- bootstrap runner toolchain path
- include nvm node bins in command path
- bootstrap command step toolchain path

## [0.110.0] - 2026-04-27

### Added
- add sync diff preview
- declare rig resources
- add no-spec-edit rebase verb

## [0.109.0] - 2026-04-27

### Added
- sync component stacks
- push materialized targets

## [0.108.0] - 2026-04-27

### Added
- support agentic result artifacts and run summaries

## [0.107.0] - 2026-04-27

### Added
- allow component bench config

## [0.106.0] - 2026-04-27

### Added
- support reporting remote override

## [0.105.0] - 2026-04-27

### Added
- derive PR next-action labels
- add workspace portfolio view
- add failing check drilldown

### Fixed
- use installed id for rig lookup

## [0.104.0] - 2026-04-27

### Added
- add --runs N for cross-spawn distribution math

## [0.103.0] - 2026-04-27

### Added
- render native outputs for reconcile
- update installed package sources
- centralize runner support contracts
- detect stale Homeboy CLI argument shapes
- detect stale Homeboy CLI invocations
- expose command surface registry
- detect weak test hygiene
- manage installed rig sources
- add dev app launcher
- detect facade passthrough classes
- install shareable rig packages
- expose failed tests in output
- add requested PHP drift detectors
- order pipeline steps by dependency graph
- add rig component matrix
- add scenario discovery
- add component set attention reports
- add variance-aware metric comparisons
- pass rig-declared workloads to runners
- support shared dependency paths
- default baseline rig — auto-upgrade single-rig runs into comparisons
- add measurement-phase tag (cold/warm/amortized) to BenchMetricPolicy

### Changed
- consolidate shared test fixtures
- disable PR auto-refactor job
- share top-N grouping

### Fixed
- flag vacuous test placeholders
- tighten detector precision
- key reconcile matches by category
- accept raw path positional targets
- centralize rig HOME isolation
- ignore inline Rust test fixtures in field patterns
- source false-positive rules from config
- normalize abstract signature declarations
- keep review-only findings out of issue filing
- harden local service supervision
- allow tagged deploys with unreleased head
- discover renamed workspace components
- classify runner infrastructure failures
- reject duplicate scenario ids
- preserve shared-state CLI flags
- restore shared-state CLI flags
- ignore nested field-shaped syntax
- clarify build and review setup guidance
- simulate missing changelog in dry run
- parse positional bump argument
- set restart_required only for source installs

## [0.102.0] - 2026-04-26

### Added
- squash-merge detection in status + sync subcommand (closes #1570, Phase 2 of #1462)

## [0.101.0] - 2026-04-26

### Added
- add bench-audit-self workload for homeboy bench dogfood

## [0.100.0] - 2026-04-26

### Added
- homeboy stack — combined-fixes branches as a first-class primitive

## [0.99.0] - 2026-04-26

### Added
- homeboy issues reconcile + git issue close/edit primitives

## [0.98.0] - 2026-04-26

### Added
- migrate discovery + reference fingerprinting onto CodebaseSnapshot (slice 2 of #1492)
- --setting-json flag for typed settings overrides

### Fixed
- wait-ready loop in service.health http_check

## [0.97.3] - 2026-04-25

### Changed
- cut synthesis pipelines (testgen, docs generate) and demote MissingTestMethod

## [0.97.2] - 2026-04-25

### Fixed
- --output works at any position, not just pre-subcommand (#1532)

## [0.97.1] - 2026-04-25

### Changed
- split upstream_workaround + comment_blocks into submodules

## [0.97.0] - 2026-04-25

### Added
- add upstream_workaround finding kind
- CodebaseSnapshot + FingerprintIndex primitives (slice 1 of #1492)

### Fixed
- apply --only / --exclude to read-only audit findings

## [0.96.0] - 2026-04-25

### Added
- patch step, external services, newer_than check

## [0.95.0] - 2026-04-25

### Added
- cross-rig comparison — same workload across multiple rigs (closes #1523)
- add --fix flag dispatching to the canonical refactor pipeline

### Fixed
- missing_test_method recognizes descriptive test names

## [0.94.1] - 2026-04-25

### Fixed
- count_body_lines counts actual body, near_duplicate honors trivial-method list

## [0.94.0] - 2026-04-25

### Added
- --report=pr-comment markdown renderer (closes #1509)
- --shared-state and --concurrency for multi-instance workloads
- homeboy git stack — read-only stack inspection
- scoped audit + lint + test umbrella (closes #1500)

### Changed
- skip signature_check tests when rust grammar missing
- serialize HOME env overrides with a module-local mutex

## [0.93.0] - 2026-04-25

### Added
- rebase, cherry-pick, --force-with-lease + rig GitOps

## [0.92.0] - 2026-04-25

### Added
- CWD detection + --path on every verb

## [0.91.0] - 2026-04-25

### Added
- support generic metric policies

## [0.90.2] - 2026-04-25

### Fixed
- cfg-gate symlink call in pipeline.rs (round 2 of #1496)

## [0.90.1] - 2026-04-25

### Fixed
- gate service supervisor behind #[cfg(unix)] so Windows builds

## [0.90.0] - 2026-04-25

### Added
- gate autofix by finding confidence
- add --rig flag for rig-pinned benchmarking (closes #1466)
- add verification phase contract
- introduce rig primitive for local dev environments (Phase 1, closes #1461)
- add Bench capability — sibling of Lint/Test/Build with p95 regression ratchet
- --footer / --footer-file on sectioned pr comment (closes #1470)
- --path flag on git issue/pr subcommands for unregistered checkouts
- sectioned PR comment primitive (closes #1348)
- shared-scaffolding detector (closes #1272)
- dead-guard detector (closes #1270)
- deprecation-age detector (closes #1271)
- GitHub issue and PR primitives on `homeboy git`
- repeated-literal-shape detector (closes #1274)
- add component.not_attached error for registered-but-unattached components
- auto-create GitHub Release after tag push
- post-write verify gate for automated refactor (#1167)
- add --fetch flag for upstream drift detection

### Changed
- chmod +x topology script in test_run_topology_script
- pass expected-commands to stop orphan-reconciliation churn
- complete changelog automation transition
- collapse pipeline/executor/resolver into straight-line script
- extract shared FileStateEntry primitive for both undo paths

### Fixed
- refresh baseline on top of #1490 (post-#1491 rebase)
- refresh baseline after #1487, #1480, #1468, #1385 merges
- split inline test methods from production methods in fingerprint (closes #1471)
- resolve three post-rig findings + refresh baseline, format main
- collapse backslash escapes in replacement templates
- invoke extension scripts directly to respect shebangs
- release pipeline errors that teach — explicit versions, recovery hints
- treat non-git install dirs as clean on update
- restore test_script() and test_mapping() accessors
- auto-init missing changelog on first release
- preserve nested HashMap lookup keys in merge_config normalization

## [0.89.1] - 2026-04-21

### Fixed
- fail fast on dirty tree before lint, ignore homeboy scratch (#1162)

## [0.89.0] - 2026-04-21

### Added
- project-scoped cli_path with Studio auto-detect (#1165)

## [0.88.11] - 2026-04-20

### Fixed
- reject intra_method_duplicate auto-removal inside open expressions (#1164)

## [0.88.10] - 2026-04-20

### Fixed
- suppress unreferenced_export false positives on hook callbacks and same-file references (#1149)

## [0.88.9] - 2026-04-20

### Fixed
- align dry-run files_modified with what --write actually applies (#1159)

## [0.88.8] - 2026-04-18

### Changed
- Remove pure planner artifacts (Phase 5a of #1041)
- Phases 3-6: RefactorPrimitive cleanup, EditOp alignment, serde reporting (#1041)
- Wire propagate command through apply_edit_ops()
- Clean up stale doc comments referencing removed apply chain
- Remove legacy InsertionKind dispatch chain — 1,500+ lines of dead code
- Wire apply_edit_ops() into the fixer pipeline
- cargo fmt on edit_op_apply.rs
- Revert "chore(ci): homeboy autofix — refactor (1 files, 15 fixes)"
- Split apply logic into edit_op_apply.rs to fix audit GodFile/HighItemCount
- Add apply logic for EditOp — resolve_anchor, apply_edit_ops_to_content, apply_edit_ops

### Fixed
- surface PHPUnit/runner stdout+stderr on test failure (#1143)
- component create auto-detects changelog path (#1128)
- deploy cluster — component set id round-trip + non-git local_path (#1140, #1141)
- send HOMEBOY_FIX_ONLY=1 to the extension in lint/test fix stages (#1145)
- auditor false-positives for namespaces, imports, unused params (#1134, #1135, #1136)
- deploy trio — resolver, Studio cli_path, --head branch warning (#1137, #1138, #1139)
- discover standalone components from ~/.config/homeboy/components/ (#1131)
- filter release/version-bump commits from changelog and auto-discover changelog path (#1127, #1128)
- Fix orphaned test false positives on behavioral/scenario test names

## [0.88.7] - 2026-04-08

### Fixed
- replace cron with push trigger for release workflow

## [0.88.6] - 2026-04-07

### Fixed
- skip import insertion when alias collides with existing import

## [0.88.5] - 2026-04-04

### Fixed
- raw string awareness in orphaned test brace counter

## [0.88.4] - 2026-04-04

### Changed
- refactor engine owns all fix application — lint + test

## [0.88.3] - 2026-04-04

### Fixed
- validate trait extraction — PSR-4, body comparison, line validation

## [0.88.2] - 2026-04-03

### Changed
- fix formatting in version_overrides.rs

### Fixed
- always pass --allow-root to WP-CLI in WordPress deploy

## [0.88.1] - 2026-04-02

### Changed
- Extract skill to standalone homeboy-skills repo
- Update audit baseline after file-level components merge
- Add file-level component deploy strategy
- Remove .homeboy-build-meta.json sidecar — one homeboy file per repo

### Fixed
- apply cargo fmt formatting for release
- ScopedExtensionConfig captures flat extension settings

## [0.88.0] - 2026-03-31

### Added
- add autofix safety guards to refactor --write pipeline
- homeboy upgrade now updates all extensions including linked ones
- make component ID optional for audit/lint/test/refactor/scaffold
- add --git-identity flag for CI bot commits
- skip lint/test stages when cached output shows clean pass
- add --commit and --git-identity flags
- resolve shallow clone ancestry for --changed-since diffs

### Fixed
- resolve Rust 2021 reserved prefix compile errors blocking release
- remove dead fields to eliminate all compiler warnings
- auto-detect deploy ownership from parent directory instead of target
- three bugs — CSS in rename, stale deploy, release --deploy skip

## [0.87.1] - 2026-03-28

### Changed
- Apply cargo fmt formatting
- Move raw string detection to grammar engine, fix orphan heuristic
- Add build provenance tracking and deploy warning for unreleased commits
- Add EditOp conversions for propagate and transform commands
- Add shared EditOp enum — canonical vocabulary for file edits
- Migrate comment_fixes and intra_duplicate_fixes to use builder helpers
- Promote orphaned test deletion when source file is deleted
- Promote more intra-method duplicates to automated fix

### Fixed
- Fix two autofix false positives exposed by CI run
- Fix orphaned test fixer matching functions inside string literals

## [0.87.0] - 2026-03-28

### Added
- support multi-component refactors and root-aware artifact deploys
- streamline gate-refactor — apply fixes directly, no dry-run
- refactor --from audit reads cached output when available
- add RunDir orchestration contract for pipeline step I/O

### Changed
- simplify source-driven automation flow
- Refactor scaffold/autofix boundaries and remove safe-plan gating
- replace inline release autofix with homeboy-action
- --bump directive + BREAKING CHANGE body detection

### Fixed
- remove 3 broken auto-generated test stubs in git::changes
- apply cargo fmt to resolve lint failures
- fail release when changelog target stays stale
- harden release packaging and unsafe autofix paths
- scope refactor generation before planning fixes
- keep decompose from extracting invalid root fragments
- use engine symbol data in export and duplicate fixers
- harden autofix structural parsing and import application
- unblock release by applying rustfmt cleanups
- stabilize audit signature mismatch baselines
- decompose algorithm quality — 4 fixes for cross-fixer conflicts and item extraction
- improve autofix fixer quality — prevent 4 classes of broken output
- use positional arg for extension install in release workflow
- always rebuild before deploy — remove stale artifact reuse (#991)
- import_add fixer skips locally-defined symbols
- apply cargo fmt to resolve CI lint failures
- revert broken autofix decompose (second occurrence)
- revert broken autofix decompose, add clean-tree guard for refactor

## [0.86.2] - 2026-03-24

### Changed
- remove sandbox from refactor planner, operate on working tree

## [0.86.1] - 2026-03-24

### Fixed
- merge same-file fixes before applying to prevent brace corruption

## [0.86.0] - 2026-03-24

### Added
- directory-based config hierarchy — fleet, project, and component levels
- add --context filter to refactor rename
- add hoist_static transform context + convert Regex to LazyLock
- richer type introspection for test generation — field-level assertions
- add --user override and per-server env to fleet exec/ssh
- add repeated struct field pattern detection
- add shadow module detection audit rule
- expand intra-method duplicate fixer to handle non-adjacent blocks
- add autofix for legacy_comment and near_duplicate findings
- detect error propagation branches from ? operator
- async function test generation + is_async on TestPlan
- surface remote_owner in component list + warn on WordPress deploy
- component create --project flag and next-step hints
- wrapper-to-implementation inference + fix broken auto-generated tests
- enhance fleet status with observability dashboard (#613)
- batch version bump for multiple components (#917)
- project-scoped status dashboard with version drift view

### Changed
- remove broken autofix decompose of grammar.rs
- add concurrency group to cancel stale PR runs
- remove all internal validation from refactor — let CI handle it
- remove convergence loop from refactor command — single pass only
- hub-aware decompose grouping to prevent mega-clusters
- Add compile check between planner stages to skip broken cascades
- Fail-fast on compile errors in convergence loop
- serialize auto-refactor across overlapping release runs

### Fixed
- truncate decompose module names to 3 meaningful words
- restore branch after deploy tag checkout + use dirname for remote path
- skip intra-duplicate removal when block has unbalanced delimiters
- fast brace-balance check before expensive sandbox compile
- remove dead code from test_gen_fixes.rs
- skip dead_code removal in test modules + fix 4 pre-existing test failures
- prevent test gen from producing broken code + remove broken auto-generated tests
- sanitize condition text in test template variables + cargo fmt
- rewrite comment fixer to remove legacy code blocks, not just comments
- handle multi-line function signatures in contract extraction
- deduplicate test function names in render_test_plan
- fall back to simple assertions when test gen can't resolve value types
- generate proper PHP imports in duplicate function fixer
- deploy from clean tag clones — preserve remote_path, inherit extensions, stabilize component IDs
- auto-refactor should run even when quality gates fail
- sanitize condition text in generated test assertions

## [0.85.3] - 2026-03-22

### Fixed
- correct depth check in find_function_body_range for contract extraction

## [0.85.2] - 2026-03-22

### Changed
- fix rustfmt formatting in planning.rs

### Fixed
- deploy robustness — skip unrelated components, force after bump, warn on failure
- use serde snake_case for fixability by_kind keys
- use autofix: false instead of autofix-mode: disabled
- fall back to rustfmt when cargo fmt fails in sandbox

## [0.85.1] - 2026-03-21

### Fixed
- make audit and lint read-only in release pipeline
- scope monorepo releases to component subdirectories
- escape inner double quotes in generated test assertion strings
- build before tag and reflect deploy failures in JSON envelope

## [0.85.0] - 2026-03-21

### Added
- inline test module placement instead of orphaned test files (#818)
- method receiver construction for impl block methods (#818)
- cross-file type registry for project-wide struct resolution (#818)
- configurable field capture groups for PHP class property parsing (#818)
- auto-fix adjacent intra-method duplicates
- struct introspection for field-level test assertions
- wire behavioral inference into test generation pipeline

### Changed
- remove all language-specific code from core test generation

### Fixed
- drop PlanOnly fixes in write mode to avoid wasted CI work
- skip lint smoke for Safe-tier fixes in chunk verification
- exclude build artifacts from refactor sandbox
- three root causes blocking autofix write path (#818)
- format files after write in apply_fixes_chunked before lint smoke
- format sandbox between refactor stages so lint sees clean code

## [0.84.0] - 2026-03-20

### Added
- auto-fix HighItemCount findings via decompose pipeline

## [0.83.0] - 2026-03-20

### Added
- include fixability metadata in full audit output

### Changed
- pre-1.0 semver — breaking changes bump minor, not major
- remove changelog add command — release owns all changelog entries
- remove --fix from audit/lint/test — refactor owns all code changes

## [0.82.0] - 2026-03-19

### Added
- add failure-trap and write-test-results runtime helpers
- compiler warning autofixer — auto-remove unused imports, dead code, unused mut
- language-configurable param format and return type separator for contract extraction
- generate tests for MissingTestMethod findings
- wire test generation into audit fix pipeline

### Fixed
- add missing newline to empty test file to unblock release
- extract duplicate test helpers to shared module
- preserve array/object values in extension settings JSON
- defer artifact cleanup when --deploy follows release
- rename orphaned tests and update baseline to unblock release
- string-aware brace counting in find_test_function_range

## [0.81.1] - 2026-03-17

### Fixed
- const/static boundary detection handles multi-line array initializers (#841)

## [0.81.0] - 2026-03-17

### Added
- parameter removal autofix for truly unused params (#824 Phase 2)
- call-site-aware unused parameter detection (#824)
- add `homeboy validate` CLI command

### Fixed
- validate_write on all refactor write paths (#832)
- decompose mod.rs targets use parent dir, not mod/ subdir (#832)

## [0.80.0] - 2026-03-17

### Added
- refactor transform — case transforms, multi-line matching, docs
- add `homeboy version bump` as alias for `homeboy release`
- auto-discover misplaced tests + FileMove autofix
- orphaned test fixer tries rename before deletion
- test_templates in ContractGrammar + end-to-end generate_tests_for_file
- test plan generator — contract to test cases, template-rendered
- FunctionContract — language-agnostic code comprehension primitive
- run project formatter after refactor --write applies code

### Fixed
- version show warns on non-matching targets instead of silently dropping
- auto-resolve remote_path at component resolution time
- post-release hooks run even with --skip-publish

## [0.79.0] - 2026-03-17

### Added
- naming pattern convention detection for parallel filtering
- cross-file frequency filter for parallel detection
- include cross-directory convention methods in parallel detection filter
- convention-aware parallel implementation detection
- audit reference dependencies — include framework source in cross-reference analysis
- surface compiler warnings as audit findings
- post-write compilation validation gate
- post-write compilation validation gate for all code-modifying commands
- expose fixability counts in standard audit output
- deploy from GitHub release artifacts
- centralize execution context resolution
- deploy from GitHub release artifacts — skip local builds when remote_url is set
- centralize execution context resolution for lint/test/build/audit/refactor commands

### Changed
- cargo fmt — fix formatting from autofix commits
- batch verification for audit --fix --write
- unify convention method set, apply to duplicate detection
- merge SafeAuto + SafeWithChecks into single Safe tier
- retrigger with updated extension import resolver v2
- Revert "chore(ci): homeboy autofix — refactor [duplicatefunction, orphanedtest] (11 files)"
- consolidate 11 directory walkers into codebase_scan

### Fixed
- exclude test lifecycle methods from convention expectations
- audit autofix generates real method bodies from conforming peers
- skip parallel findings when either method is convention-expected
- skip unreferenced export check for test files
- reference fingerprints must not be checked for dead code themselves
- prevent homeboy.json corruption during component operations
- repair broken autofix decompositions — imports, module names, doc comment placement
- decompose slug sanitization — hyphens produce invalid Rust module names

## [0.78.0] - 2026-03-15

### Added
- refactor move --file for whole-module relocations

### Changed
- organize refactor module + fix decompose re-exports

### Fixed
- pub use removal preserves trailing commas + treat decompose side-effects as cascading
- enable lint autofix in release pipeline + format today's code
- signature mismatch only flags isolated signatures, not variant families
- exclude CHANGELOG from docs audit by default
- remove .homeboy/audit-rules.json dual path — homeboy.json is the single source (#779)
- lint envelope trust + component path resolution (#696, #694)

## [0.77.0] - 2026-03-15

### Added
- two-step unreferenced_export fixer — narrow visibility + remove re-exports

### Changed
- move undo/ into engine/ (cross-cutting infrastructure)
- relocate audit.rs core tests to their library modules
- extract extension aggregate queries to core
- add UndoSnapshot::capture_and_save, collapse 4 duplicates
- extract deploy orchestration to core (#764, fleet automation)
- consolidate binary crate sprawl into commands/
- remove command-layer cruft (test_scope.rs, refactor_tests.rs)
- move local_files into engine/ (filesystem utility)
- unify Build execution with ExtensionRunner contract
- Resolve core/ homeless files and file-directory collisions

### Fixed
- resolve_execution_context now handles Build capability (#764)
- repair stale doc reference fixer and eliminate example-path false positives
- exclude pub(crate) functions from public_api

## [0.76.2] - 2026-03-14

### Fixed
- prevent skip list from suppressing calls to defined functions
- eliminate orphaned_internal false positives
- reduce false positives in unreferenced_export fixer guards

## [0.76.1] - 2026-03-14

### Changed
- Remove backward-compat shims and rehome homeless core modules
- reduce false positives in parallel_implementation and orphaned_test detectors

### Fixed
- eliminate unused_parameter false positives for trait methods
- prune stale refactor sandbox directories on startup

## [0.76.0] - 2026-03-13

### Added
- add orphaned test removal fixer — 709 new fixable findings

## [0.75.1] - 2026-03-13

### Changed
- remove scaffold test stub generation from autofix pipeline

## [0.75.0] - 2026-03-13

### Added
- detect orphaned test methods referencing deleted source symbols
- add generic command scope exclusions
- autofix simple broken doc references
- autofix stale doc references from audit
- add explicit fix planning sidecars

### Changed
- move auto-refactor to post-release so it never blocks releases
- run cargo fmt to fix import ordering across 44 files
- extract propagate business logic from commands/ to core/refactor/propagate.rs
- extract docs business logic from commands/ to core/
- remove standalone docs audit subcommand and dead code
- promote undo.rs to undo/ directory with snapshot + rollback split
- promote db.rs to db/ directory (operations + tunnel)
- extract transfer business logic from commands/ to core/
- convert upgrade from include! fragments to proper modules
- move ssh module into server/
- remove keychain module and keyring dependency
- promote server.rs to server/ module directory
- extract audit workflow and report into core
- consolidate compute_changed_test_files into single source of truth
- extract lint workflow and report into core
- extract test scaffold and report into core
- move project report shaping into core
- thin project command wrappers
- hide deprecated init surface
- move init report under context
- remove cleanup command surface
- establish core fleet modules
- extract fleet status module
- convert component into module directory
- extract component inventory and mutations
- extract component versioning helpers
- extract component relationship helpers
- extract component resolution module
- extract portable component module
- collapse runner preparation into execution
- move runner context setup into execution
- share extension execution plumbing
- merge main into project files branch
- move files under project
- move logs under project
- establish core project modules
- remove final utils module
- move command and core helpers into owned modules
- make project attachments explicit
- remove component local config support
- derive component inventory
- Merge origin/main into refactor/centralize-effective-component-resolution
- reuse effective component resolver
- adopt central component resolver
- centralize effective component resolution
- make component init repo-first
- remove project component registry dependency
- clean up project attachment resolution
- make project attachments canonical
- use project attachments in build
- use project attachments in context and init
- let projects attach repo-backed components
- remove legacy build command support
- type project component overrides
- move build into extension domain
- move shared primitives into engine
- move codebase scan into engine
- move grammar into extension core
- thin release command
- move runtime temp paths into engine
- move lint baseline into extension domain
- move changelog into release domain
- move version into release domain
- move test domain and symbol graph
- align test lint audit and scaffold domains
- refactor(code-factory): split plan generation modules
- refactor(code-factory): remove code_audit fixer module
- refactor(code-factory): derive signatures from grammar symbols
- refactor(code-factory): move test helper parsing into plan
- refactor(code-factory): move apply content engine into refactor auto
- refactor(code-factory): move fix helpers into refactor plan
- refactor(code-factory): extract refactor plan and auto modules
- refactor(code-factory): auto-fix namespace declarations
- refactor(code-factory): auto-fix missing interface conformance
- refactor(code-factory): centralize lint and test fix requests
- refactor(code-factory): route audit source writes through refactor core
- refactor(code-factory): centralize detector-triggered refactor plumbing
- unify build around resolved extension context
- make extension runner context-only
- remove transitional extension command helpers
- let runner consume execution context
- introduce extension execution context
- make extension resolution capability-based
- centralize extension script resolution
- Revert "fix(ci): route PR and release workflows through homeboy-ci"
- make refactor source-driven
- move CI autofix into refactor phase

### Fixed
- allow synthetic component when --path provided without homeboy.json
- rewrite signature tests from PHP to Rust and fix strip_return_type paren matching
- resolve 6 pre-existing test failures blocking release
- add autofix-commands to release audit gate — was enabled but had no commands to run
- add .release-last-failed to .gitignore — unblocks continuous release
- restore --lib test compilation and add audit report/run tests
- use homeboy release dry-run for gating
- scope failed-attempt cache to current ref
- re-export planner helpers for tests
- remove final refactor ci workflow references
- use source-driven refactor autofix flow
- run refactor autofix after failing PR checks
- route PR and release workflows through homeboy-ci
- reduce planner audit surface
- track sandbox changes without git metadata
- update refactor docs and split command tests
- preserve impl blocks in type buckets

## [0.74.1] - 2026-03-09

### Changed
- remove PHPUnit-specific code and unify is_test_path

## [0.74.0] - 2026-03-09

### Added
- make baseline ratchet opt-in via --ratchet flag

### Fixed
- deduplicate levenshtein and module_path_from_file

## [0.72.0] - 2026-03-08
### Added
- enable autofix on all CI jobs + release autofix PRs
- auto-detect bump type from conventional commits
- auto-ratchet baseline after audit --fix --write resolves findings
### Fixed
- decompose rollback now covers caller files, unify snapshot systems
- repair broken imports from squash merge of feat/auto-release
- separate test files from convention groups and normalize signatures

## [0.71.1] - 2026-03-07
### Fixed
- improve test coverage precision with visibility filtering and skip patterns (#577) (audit)

## [0.71.0] - 2026-03-07
### Added
- add server health metrics to fleet status (#575) (fleet)

## [0.70.0] - 2026-03-07
### Added
- persistent undo command for write operations (#573)

## [0.69.0] - 2026-03-07
### Added
- recursive convergent autofix with decompose primitive (#572) (audit)

## [0.68.0] - 2026-03-07
### Added
- call-site impact tracing for scoped audit (#564) (#565) (audit)
### Fixed
- scoped audit exits 0 when no baseline exists anywhere (#563)

## [0.67.0] - 2026-03-07
### Added
- differential CI — only fail on findings introduced by the PR (#562)
- add version undo command (#406) (#553)
- smart decompose grouping with 5-phase semantic clustering (#552) (refactor)
- expose core runner helper (#517) (extension)
### Fixed
- deploy from latest tag by default, fleet status checks live versions (#561)
- reduce helper-file precision noise (#515) (audit)

## [0.66.0] - 2026-03-07
### Added
- grammar-driven parse_items in core + pre-write validation + god file threshold (#551)
### Fixed
- strip generated code from --fix JSON output by default (#549) (audit)

## [0.65.1] - 2026-03-07
### Fixed
- ExtensionRunner falls back to portable config when component not registered (#550)

## [0.65.0] - 2026-03-07
### Added
- autofix unreferenced exports with visibility narrowing (#548) (audit)
### Fixed
- tighten visibility for 51 unreferenced exports (#547) (audit)

## [0.64.0] - 2026-03-07
### Added
- expand autofix coverage for inline tests and placeholder scaffolds (#532) (audit)
- detect duplicated code blocks within methods (#531) (audit)

## [0.63.0] - 2026-03-06
### Added
- cron-triggered continuous release workflow (#530)

## [0.62.1] - 2026-03-06

### Fixed
- changelog dedup, --skip-publish flag, remove redundant cargo publish hook (#528)

## [0.62.0] - 2026-03-06

### Added
- enable audit autofix on PRs and release pre-gate (#527)

### Fixed
- version bump dry-run no longer mutates changelog or bypasses lint baseline (#526)

## [0.61.0] - 2026-03-06

### Added
- standardize component resolution for release and audit commands (#525)

## [0.60.0] - 2026-03-06

### Added
- add convergent autofix engine (#514)

### Fixed
- load portable extensions (baselines, extensions config) for path-based lint/test commands in CI
- add missing source file in dedupes_missing_test_file_creation test
- load portable extensions for path-based commands (#519)
- repair 0.59.0 release notes

## [0.59.0] - 2026-03-06

### Added
- add audit impact projection for refactor decompose plans

### Changed
- decompose the upgrade core into include fragments for a smaller, more modular implementation

### Fixed
- add targeted rename controls for safer refactor test migrations (#503)
- dedupe decompose items before grouped moves
- keep decompose tests black-box while removing unused exports
- Fixed scoped audit exit codes to ignore unchanged legacy outliers in changed-since runs
- restore crates.io publishing in release CI

## [0.58.1] - 2026-03-06

### Fixed
- add portable component id for action validation

## [0.58.0] - 2026-03-06

### Added
- add extension-driven test topology policy

### Changed
- cover topology helpers and script execution
- track homeboy-action via v1 tag (#502)

### Fixed
- restore legacy hook wording and tune marker matching
- resolve release-gate drift and rebaseline

## [0.57.0] - 2026-03-05

### Added
- detect legacy and stale comment markers (#500)
- runner step contract and generic output parser substrate (#499)
- add configurable layer ownership rules (#498)
- add structured findings baseline contract (#497)
- add capability probes and CI-focused JSON summaries (#496)
- feat(test/docs): support path-first runs in dogfood workflows (#495)
- add shared --fix outcome primitive (#493)
- detect directory sprawl hotspots (#486)
- block under-bumped version bumps by default (#481)
- add decompose planning mode for large-file refactors (#476)
- feat(audit fix): scaffold missing test methods as ignored TODO tests (#480)
- feat(audit fix): scaffold missing test files from coverage findings (#479)

### Changed
- pin homeboy-action to v1.1.1 across workflows (#494)
- cover resolve_binary_on_path lookup (#401)

### Fixed
- correct --analyze aggregate totals when parser omits counts (#484)

## [0.56.1] - 2026-03-05

### Added
- include-fragment coverage handling and bulk JSON recipes (#468)
- changed-since impact-scoped test execution (#448)

### Changed
- decompose core deploy orchestration into focused modules (#458)

### Fixed
- include explicit ids in component list output (#455)
- honor flag-only project/component args and improve selection errors (#454)
- support [Next] alias for unreleased section (#456)
- fix(test-drift): tighten safe literal token filtering for auto-fix
- prevent homeboy flags leaking into test runners (#446)
- remove duplicate Next section from changelog

## [0.56.0] - 2026-03-04

### Added
- test scaffold — generate test stubs from source file conventions (#422)
- extract generic codebase scanner with variant discovery for refactor rename
- cross-separator variant generation and improved boundary detection for refactor rename
- scope audit to changed files with --changed-since flag (#416)
- test drift detection — cross-reference production changes with test files (#423)
- refactor transform — regex find/replace across codebases (#410)
- test failure analysis — cluster by root cause and suggest fixes (#421)
- test baseline ratchet — CI floor for pass/fail counts (#411)
- baseline/ratchet integration for docs audit and cleanup (#417)
- add generic baseline/ratchet primitive to utils (#413)

### Changed
- extract shared CLI arg groups via Clap flatten (#436)
- run audit job independently + fix formatting drift
- use homeboy-action with source build for audit + auto-issue

### Fixed
- resolve merge conflict between shared arg groups and test scaffold
- resolve Rust 1.93 clippy warnings and formatting drift
- build homeboy from source in CI audit instead of downloading release binary (#418)
- prevent release pipeline from publishing without binaries


## [0.55.0] - 2026-03-03

### Added
- add fleet exec — run commands across all projects via SSH

### Fixed
- docs audit now classifies example paths as Example confidence, not Unclear
- enable audit baseline comparison in CI — only fail on new drift
- hide --serial flag (reserved for future parallel mode) and fix description

## [0.54.1] - 2026-03-03

### Fixed
- fall back to two-dot diff when three-dot fails in shallow CI clones (#397)
- resolve upgrade panic by looking up binary on PATH instead of /proc/self/exe (#398)

## [0.54.0] - 2026-03-03

### Changed
- update audit baseline for v0.53.0 (459 findings, 70% alignment)
- add pre-release quality gate to release workflow

### Fixed
- deterministic duplication fingerprints for stable baselines (#394)
- make release step idempotent for cargo-dist v0.31.0

## [0.53.0] - 2026-03-03

### Added
- add --coverage and --coverage-min flags (#392)
- auto-pull and version verification before deploy (#381)
- add pre-release code quality gate (lint + test) (#375)
- add --path flag for CI-friendly path override (#379)
- add --changed-since <ref> flag for CI-friendly changed-file linting (#377)

### Changed
- remove docs scaffold subcommand (#389)
- Add structural test coverage gap detection (#373) (#388)
- Add dead code detection to audit pipeline (#384) (#387)
- add audit baseline ratchet — only fail on NEW findings (#383)
- add PR workflow with build/test + homeboy audit dogfooding (#380)

### Fixed
- fix build.rs raw string delimiter for docs with special characters (#390)
- fix release workflow cargo-dist version mismatch (#390)

## [0.52.1] - 2026-03-02

- fix(test): --path and --fix flags now correctly parsed by test command (#366)

## [0.52.0] - 2026-03-02

### Added
- Add refactor propagate subcommand for struct field propagation
- Add docs map command with mechanical markdown generation from source code
- Add deploy integration test suite with 29 tests covering safety chain, template rendering, and error messages
- Add planned/skipped counts to ProjectsSummary for accurate multi-project deploy reporting

### Changed
- Improve docs map output quality — module naming, cross-references, large module splitting
- Rewrite SKILL.md as agent bootstrap with discovery-first approach
- Add group size threshold, skip constructors, and dynamic namespace detection in code audit

### Fixed
- Add deploy safety guard — prevent deploying to shared parent directories (#353)
- Improve 'no components configured' error with actionable details and skipped component info (#329)
- Fix dry-run and check modes reporting 'deployed' status instead of 'planned' in multi-project deploys (#359)
- Improve fleet/multi-project deploy resilience — skip unknown projects instead of aborting

## [0.51.0] - 2026-02-28

### Added
- Add refactor rename command with case-variant awareness and word-boundary matching (#283)
- Add --literal mode for refactor rename — exact string matching without boundary detection (#299)
- Add collision detection in refactor rename dry-run — warns on duplicate identifiers and file conflicts (#292)
- Add snake_case compound matching in refactor rename — matches terms inside snake_case identifiers (#291)
- Add extension versioning with semver constraint matching (^, ~, >=, etc.) and auto-update checks on startup (#285)
- Add extension-powered language extractors — fingerprinting moved from built-in to extensions (#286)
- Add smart import detection for code audit — grouped imports, path equivalence, usage checking
- Add ImportAdd fix kind for auto-resolving missing import findings in code audit

### Changed
- Rename modules to extensions across entire codebase — CLI, config, docs, extensions repo (#284)
- Rename HOMEBOY_MODULE_PATH/ID env vars to HOMEBOY_EXTENSION_PATH/ID (#296)
- SKIP_DIRS (build, dist, target) only skipped at root level — nested dirs like scripts/build/ are now scanned (#297)
- Update README with new repo description, refactoring section, and extension versioning
- Normalize CmdResult type alias and dispatch pattern across all command modules
- Deprecate version set in favor of version bump (#259)

### Fixed
- Fix PHP method regex to handle multi-keyword modifiers in code audit
- Fix import regex to capture grouped imports correctly in code audit
- Fix false 'unconfigured version target' warning for already-configured PHP constants (#261)
- Fix version bump error messages to include field name and problem (#258)
- Handle cargo-dist subdirectory layout in upgrade script (#256)
- Clean target directory before archive extraction to prevent stale files (#257)
- Allow multiple version targets per file (#262)
- Surface post-release hook failures to stderr with non-zero exit code (#255)
- Normalize mut parameter modifier in signature comparison for code audit (#275)

## [0.50.1] - 2026-02-28

### Changed
- Replace scp -r with rsync for directory deploys (mirrors source exactly)

### Fixed
- Deploy uses rsync --delete to clean up stale files on target servers (#253)
- Detect local IPs on deploy to skip SSH when agent runs on the same server (#236)

## [0.50.0] - 2026-02-27

### Added
- Add code audit system with auto-discovery, convention detection, and drift analysis

- Add portable homeboy.json config with post:release hooks
- Add audit --fix with smart stub generation, naming/plural tolerance, and confidence filtering
- Add audit --baseline for drift comparison over time
- Add audit interface/trait compliance, cross-directory convention, signature consistency, and namespace/import detection

### Changed
- Suggest fix when version bump fails due to missing changelog target

### Fixed
- Fix version set --path not committing/tagging in correct repo
- Fix version set silently skipping changelog update
- Fix deploy artifact name mismatch with HOMEBOY_COMPONENT_ID env var

## [0.49.1] - 2026-02-25

### Changed
- Batch 3: remove 11 dead functions, narrow visibility across codebase
- Batch 2: unify ProjectsSummary, remove dead code, narrow visibility
- Batch cleanup: dead fns, to_details helper, serialize_with_id, deploy failed() constructor, visibility fixes
- Extract deploy_components() into focused single-concern functions
- Remove dead utility functions (~182 LOC)
- Remove --from-repo flag and build_from_repo_spec (~137 LOC)
- Standardize rename and delete_safe as universal entity primitives
- Adopt consistent logging with log_status! macro and to_json_string helper
- Replace all Error::other() escape hatches with specific error codes
- Add CWD auto-discovery for unregistered repos with homeboy.json
- Layer portable homeboy.json as live runtime defaults on component load
- Extract shared DynamicSetArgs processing, migrate project set
- Make global config writes atomic + warn on parse failures
- Replace production unwrap() calls with proper error handling (#192)
- Code quality sweep: consolidate duplicates, fix safety issues (#191)

## [0.49.0] - 2026-02-25

### Added
- Remote hook execution for post:deploy hooks via SSH with template variable expansion
- Extension dependency validation with actionable install error messages
- Path override flag for build, lint, test, and version commands
- Portable homeboy.json config for component creation from repo root

### Changed
- Improve extensions section in README and clarify local_path vs deploy target docs

### Fixed
- CLI create commands losing component id during serde serialization
- Extension install from monorepo URL creating ghost state

## [0.48.0] - 2026-02-25

### Added
- Cleanup command for config health checks (missing extensions, invalid paths, stale version targets)
- Startup update check with 24h cache notifies when newer version available
- Sibling section inference in docs generate auto-detects heading patterns from adjacent files
- Extension exec command for direct tool access without component context
- Replace @since placeholder tags during version bump
- Step and skip flags for extension run step filtering
- Docs audit supports direct filesystem paths without component registration
- Local flag on logs commands for agent/on-server mode
- Dedicated flags on component set for common fields

### Changed
- Extension manifests use nested capability groups (deploy, audit, executable, platform) — breaking JSON schema change
- Remove RawModuleManifest bridge (270 lines); capability structs deserialize directly
- General hook system replaces per-lifecycle hook executors (pre:version:bump, post:version:bump, post:release, post:deploy)
- entity_crud! macro generates standard CRUD wrappers, replacing per-entity output structs
- Remove Box::leak from dynamic extension CLI registration

### Fixed
- Entity set commands replace array fields by default instead of merging
- Lint changed-only passes absolute paths to extension runners
- Enable multiline mode for version target regex patterns
- Dynamic key-value flags on entity set commands fail with JSON parse error
- Fetch tags before baseline detection to prevent stale baseline_ref
- Skip redundant builds during deploy and detect self-deploy
- Swap ahead/behind parsing in remote_sync check
- Default to excluding CHANGELOG.md from docs audit

## [0.47.1] - 2026-02-23

### Changed
- Omit zero-value feature coverage fields from docs audit JSON output

### Fixed
- Filter Windows filesystem paths (e.g., AppData\Roaming) from class name extraction in docs audit
- Improve example context detection for 'this creates', 'would create', 'typically:' patterns

## [0.47.0] - 2026-02-23

### Added
- Add total_features and documented_features counts to docs audit summary for coverage reporting
- Include doc_context (surrounding lines) in broken reference output for faster remediation
- Add claim confidence classification (real/example/unclear) to docs audit, with code-block awareness and placeholder name detection

### Changed
- Rewrite docs audit action strings with source-of-truth framing (code is authoritative, docs must be updated to match)

## [0.46.0] - 2026-02-23

### Added
- Dedicated `status` command for focused, actionable component overview with filtering flags (`--uncommitted`, `--needs-bump`, `--ready`, `--docs-only`, `--all`) (#121, #119)
- `transfer` command supports local-to-remote (push) and remote-to-local (pull) in addition to server-to-server (#115)
- Post-deploy cleanup of build dependencies via extension-defined `cleanup_paths` and component `auto_cleanup` flag (#105)
- Configurable `docs_dir` and `docs_dirs` fields for component documentation audit
- Multi-directory docs scanning with automatic README inclusion
- `remote_owner` chown support in deploy for explicit file ownership

### Fixed
- `component set` now rejects unknown fields instead of silently dropping them; prevents false success when using `extension` (singular) instead of `extensions` (plural) (#124)
- Deploy command accepts component-only target like build command (#120)
- Double-escaped backslashes in version patterns are normalized at both parse and load time (#116)
- Audit feature patterns now scan all source files, not just changed ones
- Git-deploy components skip artifact resolution (#108)

### Improved
- Missing-extension errors on lint/test/build now include remediation hint: "Add a extension: homeboy component set <id> --extension <extension_id>" (#123)
- Init detects missing extension configuration as a config gap with auto-suggested extension type
- Clearer error message when changelog is not configured (#117)
- Usage examples added to `changelog add --help` (#118)

## [0.45.2] - 2026-02-17

### Fixed
- fix: allow git-deploy components without build artifacts

## [0.45.1] - 2026-02-17

### Added
- Undocumented feature detection in docs audit via extension audit_feature_patterns (#104)

## [0.45.0] - 2026-02-16

### Added
- Extension flag for component create and set (--extension)
- Auto-detect extension from component context in homeboy test

### Removed
- Fleet sync command deprecated — use homeboy deploy instead
- 800+ lines of hardcoded OpenClaw-specific sync logic removed from core

### Fixed
- docs_audit absolute path verification bug — Path::join with absolute paths bypassed source tree check

## [0.44.4] - 2026-02-16

### Fixed
- SSH non-interactive commands now use BatchMode, ConnectTimeout, and ServerAliveInterval to prevent hangs (#88)
- Version target patterns are validated at create time — rejects template syntax and missing capture groups (#90)
- component set now supports --version-target flag like component create (#91)

## [0.44.3] - 2026-02-15

### Fixed
- version bump: run pre_version_bump_commands after bump to keep generated artifacts (e.g. Cargo.lock) in the release commit
- deploy: upload to temp file + atomic mv to avoid scp 'Text file busy' when replacing running binaries

## [0.44.2] - 2026-02-15

### Fixed
- ssh: allow multi-arg non-interactive commands; improve non-TTY guidance

## [0.44.1] - 2026-02-15

### Fixed
- Update Cargo.lock after 0.44.0 release

## [0.44.0] - 2026-02-14

### Added
- Fleet sync command (homeboy fleet sync) — sync OpenClaw agent configs, skills, and tools across fleet servers with manifest-driven categories, JSON merging, auto-detection of OpenClaw home paths, ownership fixing, and dry-run support

## [0.43.1] - 2026-02-13

### Fixed
- Handle uncommitted changelog gracefully in version bump (#78)

- fix: scope --allow-root injection to wordpress extension only
- Better error message for missing unreleased changelog section
- Revert Stdio::null on git commands (broke HTTPS credential helper)

## [0.43.0] - 2026-02-13

### Added
- Support aliases for components, projects, and servers (#34)
- Detect and warn about outdated extensions in homeboy init (#26)
- Automatic retry with backoff for transient SSH failures (#51)
- Release --recover for interrupted releases (#38)
- Git-based deployment strategy (#52)

### Fixed
- Clarify local file permissions message with path and chmod modes (#9)
- Expand {{extension_path}} in project CLI command templates (#44)
- Fix environment-dependent docs audit test

## [0.42.0] - 2026-02-13

### Added
- support aliases for components, projects, and servers
- add transfer command for server-to-server file transfer (#67)
- add file download command (SCP remote-to-local)
- add class name detection to audit, fix scaffold false positives, document generate spec

### Fixed
- use non-existent path in docs audit test
- expand {{extension_path}} in project CLI command templates
- clarify local file permissions message with path and modes

## [0.41.2] - 2026-02-10

### Added
- Cross-compilation guide documenting platform requirements

## [0.41.1] - 2026-02-10

### Added
- OpenClaw skill for AI agent usage (skills/homeboy/)

## [0.41.0] - 2026-02-10

### Added
- Fleet management: create, list, show, delete, add, remove projects from fleets
- fleet status: check versions across all projects in a fleet
- fleet check: drift detection across fleet using deploy --check
- deploy --fleet: deploy component to all projects in a fleet
- deploy --shared: deploy to all projects using a component (auto-detect)
- component shared: show which projects use a component

## [0.40.4] - 2026-02-10

### Added
- Extension manifest: add Desktop runtime fields (dependencies, playwrightBrowsers, builtin actions)

### Fixed
- Parser: trim content in replace_all to match extract_all behavior (fixes version bump on files with trailing newlines)

## [0.40.3] - 2026-02-09

- Add cargo-dist release workflow for automatic homebrew tap updates

## [0.40.2] - 2026-02-09

### Added
- agnostic source directory detection for scaffold (#57)

## [0.40.1] - 2026-02-03

### Added
- add preflight remote sync check to version bump to prevent push conflicts

### Fixed
- source cargo env for source installs

## [0.40.0] - 2026-02-02

### Added
- filter merge commits from changelog auto-generation
- add --projects flag for multi-project deployment

## [0.39.5] - 2026-02-01

- inject --allow-root for root SSH deploy overrides

## [0.39.4] - 2026-01-31

### Added
- auto-inject --allow-root for root SSH users

## [0.39.3] - 2026-01-31

### Added
- support glob patterns in build_artifact

## [0.39.2] - 2026-01-31

### Added
- capture command output in JSON response

## [0.39.1] - 2026-01-28

### Added
- Display human-readable success summary after version bump/release
- Transform docs-audit from link checker to content alignment tool

## [0.39.0] - 2026-01-28

- add ValidationCollector for aggregated error reporting in version bump

## [0.38.6] - 2026-01-28

### Added
- validate conflicting version targets for same file
- add --fix flag for auto-fixing lint issues

### Fixed
- fix(docs-audit): filter false positives via extension-level ignore patterns

## [0.38.5] - 2026-01-28

- Fixing my fuck-up with version bumping

## [0.38.4] - 2026-01-28

- Make documentation guidance audit-driven with concrete commands

## [0.38.3] - 2026-01-28

- Stream test/lint output directly to terminal instead of capturing in JSON

## [0.38.2] - 2026-01-27

- Fix version bump race condition where changelog was finalized before all version targets were validated, causing 'No changelog items found' on retry after validation failure

## [0.38.1] - 2026-01-26

- Add flag-style aliases for version and changelog commands (#13, #32)

## [0.38.0] - 2026-01-26

### Added
- auto-generate changelog entries from conventional commits (#25)

## [0.37.5] - 2026-01-26

### Added
- Add --base64 flag to component/server set commands to bypass shell escaping (#24)

### Fixed
- Fix quote-aware argument splitting in normalize_args() for WP-CLI eval commands (#30)

## [0.37.4] - 2026-01-26

### Fixed
- Add --component option alias for changelog add (#32)

## [0.37.3] - 2026-01-26

### Fixed
- Graceful version bump when changelog already finalized for target version

## [0.37.2] - 2026-01-26

### Fixed
- Case-insensitive enum arguments for --type and BUMP_TYPE (closes #29)

## [0.37.1] - 2026-01-26

### Fixed
- Allow uncommitted changelog and version files during release (fixes #28)

## [0.37.0] - 2026-01-25

- Add configurable lint and test script paths via extension manifest (lint.extension_script, test.extension_script)

## [0.36.4] - 2026-01-24

### Removed
- Remove --force flag from version bump and release commands (bypassing validation defeats its purpose)

## [0.36.3] - 2026-01-23

- Add success_summary to pipeline output for human-readable release summaries

## [0.36.2] - 2026-01-23

- Fix error message visibility in internal_unexpected errors

## [0.36.1] - 2026-01-23

### Added
- Add changelog entry awareness to changes command

## [0.36.0] - 2026-01-23

- feat: distinguish docs-only commits from code changes in init command (#16)

## [0.35.1] - 2026-01-23

- Add clean working tree hint to changelog validation errors

## [0.35.0] - 2026-01-23

- feat: entity suggestion for unrecognized subcommands

## [0.34.1] - 2026-01-22

- fix: require clean working tree for version bump (removes pre-release commit behavior)

## [0.34.0] - 2026-01-22

- Add shared project/component argument resolution primitive (utils/resolve.rs)
- Add project-level build support with --all flag
- Support flexible argument order in changes command
- Add hooks system documentation
- Update agent system reminder wording

## [0.33.12] - 2026-01-22

- feat: add extension-defined CLI help configuration

## [0.33.11] - 2026-01-22

- fix: normalize quoted CLI args at entry point (closes #11)

## [0.33.10] - 2026-01-21

- Add post_release_commands support to release pipeline

## [0.33.9] - 2026-01-21

- Add context-aware component suggestions for version bump command

## [0.33.8] - 2026-01-21

- feat: Add project:subtarget colon syntax for CLI tools (both 'extra-chill:events' and 'extra-chill events' now work)

## [0.33.7] - 2026-01-21

- fix: is_workdir_clean() now correctly identifies clean repositories (fixes #6)

## [0.33.6] - 2026-01-21

### Added
- Add `component add-version-target` command for adding version targets without full JSON spec

### Changed
- Auto-insert `--` separator for trailing_var_arg commands (`component set`, `server set`, `test`) - intuitive syntax now works without explicit separator

## [0.33.5] - 2026-01-21

- Create engine/ directory with pipeline and executor extensions
- Move base_path.rs and slugify.rs to utils/

## [0.33.4] - 2026-01-21

- Remove ReleaseConfig - publish targets now derived purely from extensions with release.publish action

## [0.33.3] - 2026-01-21

- Fix publish step extension lookup by parsing prefix once in from_str (single source of truth)
- Add cleanup step to release pipeline to remove target/distrib/ after publish

## [0.33.2] - 2026-01-21

- **Release Pipeline**: Fixed architecture to use extension's `release.package` action for artifact creation instead of direct build

## [0.33.1] - 2026-01-21

- fix: add missing Build step to release pipeline

## [0.33.0] - 2026-01-21

- Refactor release system: built-in core steps (commit, tag, push) with config-driven publish targets

## [0.32.7] - 2026-01-21

- Fix release config-first: component release.steps now respected instead of overwritten with generated defaults
- Remove --no-tag, --no-push, --no-commit flags from release command (use git primitives for partial workflows)

## [0.32.6] - 2026-01-21

- Add --deploy flag to release command for automatic deployment to all projects using the component
- Add --force flag to deploy command to allow deployment with uncommitted changes
- Fix version commit detection to recognize 'Version X.Y.Z' and 'Version bump to X.Y.Z' commit formats

## [0.32.5] - 2026-01-20

- Add 'homeboy extension show' command for detailed extension inspection

## [0.32.4] - 2026-01-20

- Add build-time local_path validation with clear error messages
- Add tilde expansion (~/) support for component local_path
- Add gap_details to init output for inline config gap explanations
- Add project auto-detection for deploy when only component ID provided
- Add normalize_args() to handle both quoted and unquoted CLI tool arguments

## [0.32.3] - 2026-01-20

- Consolidate release runner, fix step ordering

## [0.32.2] - 2026-01-20

### Added
- Add validate_local_path with self-healing hints for misconfigured components

## [0.32.1] - 2026-01-20

### Refactored
- Refactor release extension into cleaner extension structure

## [0.32.0] - 2026-01-20

### Added
- Add `version bump` command as alias for release (e.g., `homeboy version bump homeboy minor`)
- Add `--no-commit` flag to release command to skip auto-committing uncommitted changes
- Add `--commit-message` flag to release command for custom pre-release commit messages
- Add version show shorthand: `homeboy version <component>` now works as `homeboy version show <component>`

### Changed
- Release command now auto-commits uncommitted changes by default (use `--no-commit` to opt-out)
- Improve build verification before release

## [0.31.1] - 2026-01-20

- Consolidate I/O primitives and option chains for cleaner code

## [0.31.0] - 2026-01-20

### Added
- Add release command flags: --dry-run (preview), --local (skip push/publish), --publish (force full pipeline), --no-tag, --no-push

### Changed
- Unify release command: 'homeboy release <component> <patch|minor|major>' now handles version bump, commit, tag, and optional push/publish in one flow

### Removed
- Remove 'version bump' command - use 'homeboy release <component> patch|minor|major' instead
- Remove 'release run' and 'release plan' subcommands - use 'homeboy release <component> patch|minor|major [--dry-run]' instead

## [0.30.16] - 2026-01-20

### Added
- Add --project/-p flag to deploy command for explicit project specification

### Refactored
- Add utils/io extension with read_file and write_file helpers for consistent error handling

### Refactored
- Add json_path_str helper for nested JSON value extraction

## [0.30.15] - 2026-01-20

### Added
- Add Refactored changelog entry type with Refactor alias
- Add stage_files function for targeted git staging operations
- Auto-stage changelog changes before version bump clean-tree check
- Add lines_to_vec helper for common string-to-vec-lines pattern

### Changed
- Replace manual error checking with validation helper utilities across codebase
- Use String::from instead of .to_string() for owned string conversions

### Fixed
- Improve orphaned tag auto-fix messaging in release pipeline

## [0.30.14] - 2026-01-20

### Changed
- Consolidate utils and create command primitives

### Fixed
- Fix changelog init --configure circular error
- Accept changelog_targets as alias for changelog_target

## [0.30.13] - 2026-01-20

- Auto-fix orphaned tags in git.tag step instead of failing with hints

## [0.30.12] - 2026-01-20

- Add pre_version_bump_commands for staging build artifacts before clean-tree check
- Improve orphaned tag hint with one-liner fix command
- Enhance version bump commit failure error with recovery guidance

## [0.30.11] - 2026-01-20

- Migrate changelog, init, and deploy to use parser utilities for version extraction and path resolution

## [0.30.10] - 2026-01-20

- Wire up version-aware baseline detection in changes() to fix stale tag mismatch
- Add unconfigured version pattern detection to init warnings
- Clarify init command help text and documentation

## [0.30.9] - 2026-01-20

### Added
- Added: Comprehensive schema, architecture, and developer guide documentation

## [0.30.8] - 2026-01-20

- Make release git.tag step idempotent to work with version bump tags
- Add release pipeline hint after version bump tagging

## [0.30.7] - 2026-01-20

### Changed
- Improve version bump error hints to explain why working tree must be clean

## [0.30.6] - 2026-01-20

### Added
- Require clean working tree before version bump with helpful hints

## [0.30.5] - 2026-01-20

### Added
- Add automatic git tag creation after version bump commits

## [0.30.4] - 2026-01-20

- Accept --json flag as no-op on commands that return JSON by default (init, test, lint, release, upgrade)

## [0.30.3] - 2026-01-20

- Add plural aliases for entity commands (servers, components, extensions)

## [0.30.2] - 2026-01-20

- Fixed: Version baseline detection now correctly identifies stale tags and falls back to release commits for accurate commit counts

## [0.30.1] - 2026-01-20

### Added
- Added: `status` alias for `init` command

### Removed
- Removed: `context` command (use `init` instead)

## [0.30.0] - 2026-01-19

- Added component auto-detection in `homeboy changes` - auto-uses detected component when exactly one matched
- Added version/baseline alignment warning in `homeboy init` when source file version differs from git baseline
- Renamed `GitSnapshot.version_baseline` to `baseline_ref` for consistency with `changes` output

## [0.29.3] - 2026-01-19

- Remove redundant fields from init JSON output (context.contained_components, context.components, context.command)
- Add gaps field to components array in init output for parent context
- Make version block conditional on managed context in init output
- Skip empty settings HashMap serialization in extension configs
- Skip null suggestion field serialization in context output

## [0.29.2] - 2026-01-19

- Add per-component release_state to init output (commits_since_version, has_uncommitted_changes, baseline_ref)

## [0.29.1] - 2026-01-19

- Add --status as visible alias for deploy --check

## [0.29.0] - 2026-01-19

- Add docs audit subcommand for link validation and staleness detection
- Change docs scaffold to require component_id for consistency with other commands
- Fix docs topic parsing to not consume flags as part of topic path
- Add agent_context_files to init output showing git-tracked markdown files

## [0.28.1] - 2026-01-19

- Add capability hints to lint and test commands for better discoverability

## [0.28.0] - 2026-01-19

- Add release state tracking to init and deploy --check for detecting unreleased work

## [0.27.13] - 2026-01-19

- Fix passthrough arguments documentation to be generic

## [0.27.12] - 2026-01-19

- Add shell quoting documentation to wp command docs
- Display subtargets in homeboy init output for project discoverability
- Support both argument orders for deploy command (project-first or component-first)
- Add CLI tool suggestions to homeboy init next_steps when extensions have CLI tools

## [0.27.11] - 2026-01-19

### Added
- Added lint summary header showing error/warning counts at top of output
- Added --sniffs, --exclude-sniffs, and --category flags for lint filtering

### Changed
- Enhanced --summary to show top violations by sniff type

### Fixed
- Fixed custom fixers ignoring --file and --glob targets

## [0.27.10] - 2026-01-19

### Added
- Add --level flag as alternative to positional bump type in version bump command

### Fixed
- Make --changed-only flag language-agnostic (removes hardcoded .php filter)

## [0.27.9] - 2026-01-19

### Added
- Add --changed-only flag to lint command for focusing on modified PHP files
- Add prerequisites validation to release plan (warns about empty changelog)

## [0.27.8] - 2026-01-19

### Fixed
- Pass HOMEBOY_MODULE_PATH environment variable to build commands

## [0.27.7] - 2026-01-19

### Fixed
- Fixed: version set no longer validates/finalizes changelog (version-only operation)
- Fixed: version show now displays all configured version targets, not just the primary

## [0.27.6] - 2026-01-19

- Fixed: settings_flags now applied during direct execution for local CLI tools

## [0.27.5] - 2026-01-19

### Added
- Add ExtensionRunner builder for unified test/lint script orchestration
- Add ReleaseStepType enum for typed release pipeline steps

### Changed
- Refactor lint and test commands to use ExtensionRunner, reducing code duplication
- Simplify deploy, version, and SSH commands with shared utilities

## [0.27.4] - 2026-01-18

### Added
- Immediate 'homeboy is working...' feedback for TTY sessions

## [0.27.3] - 2026-01-18

### Security
- Fix heredoc injection vulnerability in file write operations
- Fix infinite loop in pattern replacement when pattern appears in replacement
- Fix grep failing on single files (was always using recursive flag)
- Fix non-portable --max-depth in grep (now uses find|xargs)
- Fix race condition in file prepend operations (now uses mktemp)
- Fix inconsistent echo behavior in append/prepend (now uses printf)

### Added
- Add --raw flag to `file read` for output without JSON wrapper

### Changed
- Separate stdout/stderr in lint and test command output

## [0.27.2] - 2026-01-18

- Add granular lint options: --file, --glob, and --errors-only flags for targeted linting

## [0.27.1] - 2026-01-18

- Add --summary flag to lint command for compact output

## [0.27.0] - 2026-01-18

- feat: make build_artifact optional—extensions can provide artifact_pattern for automatic resolution
- feat: deploy command supports --project flag as alternative to positional argument
- feat: context gaps now detect missing buildArtifact when remotePath is configured
- fix: version parsing now trims content for VERSION files with trailing newlines
- docs: comprehensive README overhaul with workflow examples and extension system documentation

## [0.26.7] - 2026-01-18

- Add `homeboy lint` command for standalone code linting via extension scripts
- Add `--skip-lint` flag to `homeboy test` to run tests without linting
- Add `pre_build_script` hook to extension BuildConfig for pre-build validation

## [0.26.6] - 2026-01-18

### Added
- NullableUpdate<T> type alias for three-state update semantics in CLI commands

### Changed
- refactor extension.rs into extension/ directory with focused submodules (manifest, execution, scope, lifecycle, exec_context)
- replace .unwrap() calls with .expect() for safer error handling across codebase
- extract duplicate template variable building into DbContext::base_template_vars()
- unify scp_file and scp_recursive into shared scp_transfer() function
- use OnceLock for lazy regex compilation in template resolution

### Fixed
- load_all_modules() calls now use unwrap_or_default() to handle errors gracefully

## [0.26.5] - 2026-01-18

- feat: add --stream and --no-stream flags to extension run command for explicit output control
- feat: add HOMEBOY_COMPONENT_PATH environment variable to test runners
- feat: make ExtensionExecutionMode enum public for extension integration

## [0.26.4] - 2026-01-18

- feat: new test command for running component test suites with extension-based infrastructure

## [0.26.3] - 2026-01-18

- feat: enhanced extension list JSON output with CLI tool info, available actions, and runtime status flags
- feat: added context-aware error hints suggesting 'homeboy init' when project context is missing

## [0.26.2] - 2026-01-18

- Test dry-run validation

## [0.26.1] - 2026-01-18

### Fixed
- version bump command now accepts bump type as positional argument without requiring -- separator

## [0.26.0] - 2026-01-18

### Added
- Added: automatic docs topic resolution with fallback prefixes for common shortcuts (e.g., 'version' → 'commands/version', 'generation' → 'documentation/generation')

### Changed
- Changed: config directory moved to universal ~/.config/homeboy/ on all platforms (previously ~/Library/Application Support/homeboy on macOS). Users may need to migrate config files manually.

## [0.25.4] - 2026-01-18

- Fixed: changelog init now checks for existing changelog files before creating new ones, preventing duplicates

## [0.25.1] - 2026-01-17

- Enforce changelog hygiene: version set/bump require clean changelog, release rejects unreleased content

## [0.25.0] - 2026-01-17

### Fixed
- Require explicit subtarget when project has subtargets configured, preventing unintended main site operations in multisite networks

## [0.24.3] - 2026-01-17

- feat: homeboy version show defaults to binary version when no component_id provided

## [0.24.2] - 2026-01-17

- fix: upgrade restart command now uses --version instead of version show to avoid component_id error

## [0.24.1] - 2026-01-17

- fix: Improve error message when `homeboy changes` runs without component ID

## [0.24.0] - 2026-01-17

- feat: Add extension-provided build script support with priority-based command resolution

## [0.23.0] - 2026-01-16

- feat: Add settings_flags to CLI extensions for automatic flag injection from project settings

## [0.22.10] - 2026-01-16

- fix: Release pipeline always creates annotated tags ensuring git push --follow-tags works correctly

## [0.22.9] - 2026-01-16

### Fixed
- Release pipeline amends previous release commit instead of creating duplicates

## [0.22.8] - 2026-01-16

- fix: release pipeline pushes commits with tags and skips duplicate commits

## [0.22.7] - 2026-01-16

- Make path optional in logs show - shows all pinned logs when omitted

## [0.22.6] - 2026-01-16

- Add changelog show subcommand with optional component_id support

## [0.22.5] - 2026-01-16

- Allow `homeboy release <component>` as shorthand for `homeboy release run <component>`

## [0.22.4] - 2026-01-16

- Support --patch/--minor/--major flag syntax for version bump command

## [0.22.3] - 2026-01-16

### Added
- Add --type flag to changelog add command for Keep a Changelog subsection placement

### Fixed
- Improve deploy error message when component ID provided instead of project ID

## [0.22.2] - 2026-01-16

- Add --changelog-target flag to component create command
- Make build_artifact and remote_path optional in component create for library projects
- Improve git.tag error handling with contextual hints for tag conflicts

## [0.22.1] - 2026-01-16

- Update documentation to remove all --cwd references

## [0.22.0] - 2026-01-16

- **BREAKING**: Remove `--cwd` flag entirely from CLI - component IDs are THE way to use Homeboy (decouples commands from directory location)
- **BREAKING**: `version bump` now auto-commits version changes. Use `--no-commit` to opt out.
- Add `--dry-run` flag to `version bump` for simulating version changes
- Add changelog warning when Next section is empty during version bump
- Add template variable syntax support for both `{var}` and `{{var}}` in extract commands
- Add deploy override visibility in dry-run mode with "Would..." messaging
- Create unified template variables reference documentation

## [0.21.0] - 2026-01-16

- Add generic extension-based deploy override system for platform-specific install commands
- Add `heck` crate for automatic camelCase/snake_case key normalization in config merges
- Fix SIGPIPE panic when piping CLI output to commands like `head`
- Fix `success: true` missing from component set single-item responses
- Fix deploy error messages to include exit code and fall back to stdout when stderr is empty

## [0.20.9] - 2026-01-15

- Omit empty Unreleased section when finalizing releases

## [0.20.8] - 2026-01-15

- Add init snapshots for version, git status, last release, and changelog preview
- Surface extension readiness details with failure reason and output
- Omit empty Unreleased section when finalizing releases

## [0.20.7] - 2026-01-15

- Add -m flag for changelog add command (consistent with git commit/tag)
- Support bulk changelog entries via repeatable -m flags
- Add git.tag and git.push steps to release pipeline

## [0.20.6] - 2026-01-15

- add init next_steps guidance for agents

## [0.20.5] - 2026-01-15

- Add git.commit as core release step (auto-inserted before git.tag)
- Add pre-flight validation to fail early on uncommitted changes
- Add PartialSuccess pipeline status with summary output
- Remove GitHub Actions release workflow (replaced by local system)

## [0.20.4] - 2026-01-15

- Add release workflow guidance across docs and README
- Expose database template vars for db CLI commands

## [0.20.3] - 2026-01-15

- **Release system now fully replaces GitHub Actions** - Complete local release pipeline with package, GitHub release, Homebrew tap, and crates.io publishing
- Fix extension template variable to use snake_case convention (`extension_path`)
- Fix macOS bash 3.x compatibility in extension publish scripts (replace `readarray` with POSIX `while read`)
- Add `dist-manifest.json` to .gitignore for cleaner working directory

## [0.20.2] - 2026-01-15

- Prepare release pipeline for extension-driven publishing

## [0.20.1] - 2026-01-15

- Fix release pipeline executor and extension action runtime

## [0.20.0] - 2026-01-15

- Add parallel pipeline planner/executor for releases
- Add component-scoped release planner and runner
- Support extension actions for release payloads and command execution
- Add extension-driven release payload context (version/tag/notes/artifacts)
- Add git include/exclude file scoping
- Add config replace option for set commands
- Improve changelog CLI help and detection

## [0.19.3] - 2026-01-15

- Remove agent-instructions directory - docs are the single source of truth
- Simplify build.rs to only embed docs/
- Update README with streamlined agent setup instructions

## [0.19.2] - 2026-01-15

- Add post_version_bump_commands hook to run commands after version bumps
- Run cargo publish with --locked to prevent lockfile drift in releases

## [0.19.1] - 2026-01-15

- fix: `homeboy changes` surfaces noisy untracked hints and respects `.gitignore`

## [0.19.0] - 2026-01-15

- feat: add `homeboy config` command for global configuration
- feat: configurable SCP flags, permissions, version detection patterns
- feat: configurable install method detection and upgrade commands
- fix: `homeboy docs` uses raw markdown output only, removes --list flag

## [0.18.0] - 2026-01-15

- Add belt & suspenders permission fixing (before build + after extraction)
- Add -O flag for SCP legacy protocol compatibility (OpenSSH 9.x)
- Add verbose output for deploy steps (mkdir/upload/extract)
- Add SSH auto-cd to project base_path when project is resolved
- Fix changelog finalization error propagation with helpful hints
- Inherit changelog settings from project when component has single project

## 0.17.0

- Agnostic local/remote command execution - db, logs, files now work for local projects
- Init command returns structured JSON with context, servers, projects, components, and extensions
- New executor.rs provides unified command routing based on project config
- Renamed remote_files extension to files (environment-agnostic)

## 0.16.0

- **BREAKING**: JSON output now uses native snake_case field names (e.g., project_id, server_id, base_path)
- Remove all serde camelCase conversion annotations
- Consolidate json extension into config and output extensions

## 0.15.0

- Added bulk merge support for component/project/server set commands
- Improved coding-agent UX: auto-detect commit message vs JSON, better fuzzy matching, and fixed --cwd parsing
- Refactored create flow into a single unified function
- Removed dry-run mode and related behavior
- Improved auto-detection tests
- Included pending context and documentation changes

## 0.14.0

- Merge workspace into single crate for crates.io publishing
- Add src/core/ architectural boundary separating library from CLI
- Library users get ergonomic imports via re-exports (homeboy::config instead of homeboy::core::config)

## 0.13.0

- Add --staged-only flag to git commit for committing only pre-staged changes
- Add --files flag to git commit for staging and committing specific files
- Add commit_from_json() for unified JSON input with auto-detect single vs bulk format
- Align git commit JSON input pattern with component set (positional spec, stdin, @file support)

## 0.12.0

- Add `homeboy upgrade` command for self-updates
- Improve `homeboy context` output for monorepo roots (show contained components)
- Fix `homeboy changes` single-target JSON output envelope
- Clarify recommended release workflow in docs

## 0.11.0

- Add universal fuzzy matching for entity not-found errors
- Align changes output examples with implementation

## 0.10.0

- Refactor ID resolution and standardize resolving IDs from directory names
- Add `homeboy extension set` to merge extension manifest JSON
- Centralize config entity rename logic
- Refactor project pin/unpin API with unified options

## 0.9.0

- Add remote find and grep commands for server file search
- Add helpful hints to not-found error messages
- Refactor git extension for cleaner baseline detection
- Add slugify extension
- Documentation updates across commands

## 0.8.0

- Refactor JSON output envelope (remove warnings payload; simplify command JSON mapping)
- Unify bulk command outputs under BulkResult/ItemOutcome with success/failure summaries
- Remove per-project extension enablement checks; use global extension manifests for build/deploy/db/version defaults
- Deploy output: rename components -> results and add total to summary

## 0.7.5

- Fix Homebrew formula name: cargo-dist now generates homeboy.rb instead of homeboy-cli.rb

## 0.7.4

- Update skill documentation with changelog ops, version set, and bulk JSON syntax
- Support positional component filtering in changes command

## 0.7.3

- Support positional message argument for changelog add and git commit commands
- Add version set command for direct version assignment

## 0.7.2

- Add tiered fallback for changes command when no tags exist (version commits → last 10 commits)

## 0.7.1

- Align homeboy init docs source with agent-instructions
- Simplify changelog add --json format to match other bulk commands

## 0.7.0

- Refactor CLI commands to delegate business logic to the core library
- Add core git extension for component-scoped git operations
- Add core version extension for version target read/update utilities
- Improve changes command output for local working tree state
- Refresh embedded CLI docs and JSON output contract

## 0.6.0

- Add universal --merge flag for component/project/server set commands
- Fix changelog entry spacing to preserve blank line before next version
- Refactor core into a headless/public API; treat the CLI as one interface
- Move business logic into the `homeboy` core library and reduce CLI responsibilities
- Standardize command/output layers and keep TTY concerns in the CLI
- Introduce/expand the extension system and extension settings
- Add generic auth support plus a generic API client/command
- Remove/adjust doctor and error commands during stabilization

## 0.5.0

- Refactor deploy to use a generic core implementation
- Replace component isNetwork flag with extractCommand for post-upload extraction
- Unify extension runtime config around runCommand/setupCommand/readyCheck/env and remove plugin-specific fields
- Update docs and examples for new generic deployment and extension behavior

## 0.4.1

- Rename plugin terminology to extension across CLI/docs
- Remove active project concept; require explicit --project where needed
- Update extension manifest filename to `<extension_id>.json`

## 0.4.0

- Unify plugins and extensions under a single extension manifest and config surface
- Remove plugin command and plugin manifest subsystem; migrate CLI/db/deploy/version/build to extension-based lookups
- Rename config fields: plugins→extensions, plugin_settings→extension_settings, extensions→scoped_modules (superseded by extensions field in current releases)

## 0.3.0

- Add plugin support (nodejs/wordpress)
- Add plugin command and plugin manifest integration
- Improve deploy/build/version command behavior and outputs

## 0.2.19

- Fix inverted version validation condition to prevent gaps instead of blocking valid bumps

## 0.2.18

- Fix shell argument escaping for wp and pm2 commands with special characters
- Centralize shell escaping in shell.rs extension with quote_arg, quote_args, quote_path functions
- Fix unescaped file paths in logs and file commands
- Remove redundant escaping functions from template.rs, ssh/client.rs, and deploy.rs

## 0.2.17

- Add project set --component-ids to replace component attachments
- Add project components add/remove/clear subcommands
- Add tests for project component attachment workflows

## 0.2.15

- Derive git tag name
- Internal refactor

## 0.2.14

- Fix unused imports warnings

## 0.2.13

- Project rewrite
- Internal cleanup

## 0.2.12

- Refactor command implementations to reduce boilerplate
- Add new CLI flags support
- Fix changelog formatting

## 0.2.10

- Clean up version show JSON output

## 0.2.9

- Fix clippy warnings (argument bundling, test extension ordering)

## 0.2.8

- docs: homeboy docs outputs raw markdown by default
- changelog: homeboy changelog outputs raw markdown (removed show subcommand)

## 0.2.7

- Default JSON output envelope; allow interactive passthrough
- Require stdin+stdout TTY for interactive passthrough commands
- Standardize `--json` input spec handling for subcommands that support it (`project create --json`, `changelog --json`)
- Fix changelog finalization formatting

## 0.2.5

- added overlooked config command back in
- docs updated
- extension standardized data contract

## 0.2.4

- Restore 'homeboy config' command wiring
- Update command docs to include config

## 0.2.3

- Fix changelog finalize placing ## Unreleased at top instead of between versions
- Fix changelog item insertion removing extra blank lines between items

## 0.2.2

- Add scan_json_dir<T>() helper to json extension for directory scanning
- Refactor config list functions to use centralized json helpers
- Refactor extension loading to use read_json_file_typed()
- Internal refactor

## 0.2.1

- Default app config values are serialized (no more Option-based defaults for DB settings)
- DB commands now read default CLI path/host/port from AppConfig instead of resolve helpers

## 0.2.0

### Improvements
- **Config schema**: Introduce `homeboy config` command group + `ConfigKeys` schema listing to standardize how config keys are described/exposed.
- **Config records**: Standardize config identity via `slugify_id()` + `SlugIdentifiable::slug_id()` and enforce id/name consistency in `ConfigManager::save_server()` and `ConfigManager::save_component()`.
- **App config**: Extend `AppConfig` with `installedModules: HashMap<String, InstalledModuleConfig>`; each extension stores `settings: HashMap<String, Value>` and optional `sourceUrl` (stored in the extension manifest).
- **Extension scoping**: Add `ExtensionScope::{effective_settings, validate_project_compatibility, resolve_component_scope}` to merge settings across app/project/component and validate `ExtensionManifest.requires` (for example: `components`).
- **Extension execution**: Tighten `homeboy extension run` to require an installed/configured entry and resolve project/component context when CLI templates reference project variables.
- **Command context**: Refactor SSH/base-path resolution to shared context helpers (used by `db`/`deploy`) for more consistent configuration errors.
- **Docs**: Normalize docs placeholders (`<project_id>`, `<server_id>`, `<component_id>`) across embedded CLI documentation.

## 0.1.13

### Improvements
- **Changelog**: `homeboy changelog add` auto-detects changelog path when `changelogTargets` is not configured.
- **Changelog**: Default next section label is `Unreleased` (aliases include `[Unreleased]`).
- **Version**: `homeboy version bump` finalizes the "next" section into the new version section whenever `--changelog-add` is used.

## 0.1.12

### Improvements
- **Changelog**: Promote `homeboy changelog` from a shortcut to a subcommand group with `show` and `add`.
- **Changelog**: Add `homeboy changelog add <component_id> <message>` to append items to the “next” section (defaults to `Unreleased`).
- **Changelog**: Auto-detect changelog path (`CHANGELOG.md` or `docs/changelog.md`) when `changelogTargets` is not configured.
- **Config**: Support `changelogTargets` + `changelogNextSectionLabel`/`changelogNextSectionAliases` at component/project/app levels.
- **Version**: Write JSON version bumps via the `version` key (pretty-printed) when using the default JSON version pattern.
- **Deploy**: Load components via `ConfigManager` instead of ad-hoc JSON parsing.

## 0.1.11

### Improvements
- **Docs**: Expanded `docs/index.md` to include configuration/state directory layout and a clearer documentation index.
- **Docs/Positioning**: Refined README messaging to emphasize Homeboy’s LLM-first focus.

## 0.1.10

### Improvements
- **Extensions**: Added git-based extension workflows: `homeboy extension install`, `homeboy extension update`, and `homeboy extension uninstall`.
- **Extensions**: Added `.install.json` metadata (stored inside each extension directory) to enable reliable updates from the original source.
- **Docs/Positioning**: Updated README and docs index to reflect LLM-first focus and Homeboy data directory layout.

## 0.1.9

### Improvements
- **Project management**: Added `homeboy project list` and `homeboy project pin` subcommands to manage pinned files/logs per project.
- **Config correctness**: Project configs are a strict `ProjectRecord` (`id` derived via `slugify_id(name)`) with validation to prevent mismatched IDs and to clear `active_project_id` when a project is deleted.
- **Docs**: Updated embedded docs to reflect new/removed commands.

## 0.1.8

### Improvements
- **Versioning**: `versionTargets` are now first-class for component version management (supports multiple files and multiple matches per file, with strict validation).
- **Deploy**: Reads the component version from `versionTargets[0]` for local/remote comparisons.

## 0.1.7

### Improvements
- **Component configuration**: Support `versionTargets` (multiple version targets) and optional `buildCommand` in component config.
- **Version bumping**: `homeboy version bump` validates that all matches in each target are the same version before replacing.
- **Deploy JSON output**: Deploy results include `artifactPath`, `remotePath`, `buildCommand`, `buildExitCode`, and an upload exit code for clearer automation.
- **Docs refresh**: Updated command docs + JSON output contract; removed outdated command/contract doc.

## 0.1.6

### New Features
- **Embedded docs**: Embed `homeboy/docs/**/*.md` into the CLI binary at build time, so `homeboy docs` works in Homebrew/releases.
- **Docs source of truth**: Keep CLI documentation under `docs/` and embed it into the CLI binary.

- **Docs topic listing**: `available_topics` is now generated dynamically from embedded keys (newline-separated).

## 0.1.5

### Breaking Changes
- **Docs Command Output**: `homeboy docs` now prints embedded markdown to stdout by default (instead of paging).

### New Features
- **Core Path Utilities**: Added `homeboy_core::base_path` helpers for base path validation and remote path joining (`join_remote_path`, `join_remote_child`, `remote_dirname`).
- **Core Shell Utilities**: Added `homeboy_core::shell::cd_and()` to build safe "cd && <cmd>" strings.
- **Core Token Utilities**: Added `homeboy_core::token` helpers for case-insensitive identifiers and doc topic normalization.

### Improvements
- **Unified JSON Output**: CLI commands now return typed structs and are serialized in `crates/homeboy/src/main.rs`, standardizing success/error output and exit codes.
- **Docs & Skill Updates**: Updated documentation and the Homeboy skill.

## 0.1.4

### New Features
- **Build Command**: New `homeboy build <component>` for component-scoped builds
  - Runs a component build in its `local_path`

### Improvements
- **Version Utilities**: Refactored version parsing to shared `homeboy` core library
  - `parse_version`, `default_pattern_for_file`, `increment_version` now in core
  - Enables future reuse across CLI components

## 0.1.3

### New Features
- **Version Command**: New `homeboy version` command for component-scoped version management
  - `show` - Display current version from component's version_file
  - `bump` - Increment version (patch/minor/major) and write back to file
  - Auto-detects patterns for .toml, .json, .php files

## 0.1.2

### New Features
- **Git Command**: New `homeboy git` command for component-scoped git operations
  - `status` - Show git status for a component
  - `commit` - Stage all changes and commit with message
  - `push` - Push local commits to remote (with `--tags` flag support)
  - `pull` - Pull remote changes
  - `tag` - Create git tags (lightweight or annotated with `-m`)

### Improvements
- **Dogfooding Support**: Homeboy can now manage its own releases via git commands

## 0.1.1

### Breaking Changes
- **Config Rename**: `local_cli` renamed to `local_environment` in project configuration JSON files.

### Improvements
- **Deploy Command**: Improved deployment workflow.
- **Extension Command**: Enhanced CLI extension execution with better variable substitution.
- **PM2 Command**: Improved PM2 command handling for Node.js projects.
- **WP Command**: Improved WP-CLI command handling for WordPress projects.

## 0.1.0

Initial release.
- Project, server, and component management
- Remote SSH operations (wp, pm2, ssh, db, file, logs)
- Deploy and pin commands
- CLI extension execution
- Shared configuration across clients
