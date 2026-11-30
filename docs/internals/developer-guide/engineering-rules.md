# Engineering Rules

How to change Homeboy itself, for human contributors, coding agents, and Cooks.

## Layout

- `crates/homeboy-core` holds the services: daemon, job store, workflows,
  artifacts, extensions, and the Lab offload.
- `crates/homeboy-agents` owns agent tasks and the Cook lifecycle.
- `crates/homeboy-cli` parses commands and maps them to core services. It stays
  thin; see the [architecture cleanup map](architecture-cleanup-map.md).
- `crates/homeboy-lab-runner` runs work on a Lab runner.
- `crates/contracts/` holds wire contracts shared across crates and with
  extensions.
- `tests/core/` holds integration tests compiled into `homeboy-core`.

The two subsystems with the most fixes have their own maintainer guides:
[daemon lifecycle](daemon-lifecycle.md) and
[Cook recovery](cook-recovery.md). Read the
relevant one before changing that code.

## Rules

The rules for changing Homeboy live in [AGENTS.md](../../../AGENTS.md), where coding agents and Cooks read them on every run.
