# Changelog

This file is a historical changelog and is not kept perfectly in sync with the current implementation.

The desktop app currently shells out to the standalone Rust CLI (`homeboy`) for most operations.

For current behavior, prefer the code and other documentation (for example `docs/CLI.md`).

## [0.18.0] - 2026-12-11

### Changed
- report consistent placement and configured Lab capacity

## [0.17.0] - 2026-12-11

### Added
- report controller and daemon version skew

## [0.16.2] - 2026-12-07

### Fixed
- print the human plan for cook --preview by default

## [0.16.1] - 2026-12-05

### Changed
- slim homeboy rig to its lifecycle commands

## [0.16.0] - 2026-12-03

### Changed
- consolidate Homeboy commands under their owners

## [0.15.0] - 2026-12-03

### Changed
- make fuzz an extension-declared workload

## [0.14.0] - 2026-11-30

### Added
- homeboy git baseline runs a command against the base without git stash

## [0.13.10] - 2026-11-28

### Fixed
- prevent JSON output from overwriting fetched artifacts

## [0.13.9] - 2026-11-20

### Changed
- fold Resume into the Recover action

## [0.13.8] - 2026-11-20

### Changed
- collapse CookRunAction and remove the Promote control-plane action

## [0.13.7] - 2026-11-20

### Changed
- route recover through a Recover control-plane action

## [0.13.6] - 2026-11-18

### Changed
- fold resume and adopt into recover

## [0.13.5] - 2026-11-18

### Changed
- delete replay-provider-boundary, quarantine, and rearm verbs

## [0.13.4] - 2026-11-10

### Changed
- delete review-form-only follow-up machinery

## [0.13.3] - 2026-11-06

### Changed
- fold daemon start into ensure-running; drop binary_sha256 staleness

## [0.13.2] - 2026-11-06

### Changed
- startup recovers its dead predecessor; daemon recover is the only recovery verb

## [0.13.1] - 2026-11-06

### Changed
- the owner lock records its holder; delete process-candidate scanning

## [0.13.0] - 2026-11-06

### Added
- fold workflow instance readers into runs

## [0.12.4] - 2026-11-05

### Changed
- fold agent-task list/active into runs list --kind agent-task

## [0.12.3] - 2026-11-05

### Changed
- serve Cook artifacts and evidence from lifecycle readers

## [0.12.2] - 2026-11-05

### Changed
- move agent-task logs to runs logs

## [0.12.1] - 2026-11-05

### Changed
- fold proof and dossier into evidence flags

## [0.12.0] - 2026-11-01

### Added
- Cook composer with preview-gated submit and capacity-aware model choice
- orchestration control-plane shell with Missions, Capacity, and Runners
- add Homeboy Lab cockpit
- add CLI command browser
- add run history workspace
- add run history cli models
- add component quality workspace
- add API auth workspace
- add Git operations workspace
- add stack manager surface
- add rig management workflow
- add release planning workflow
- add benchmark workspace
- add fleet management support (Closes #12)
- add config gaps UI with fix functionality (Closes #7)
- add InitOutput parsing with extensions and config gaps

### Changed
- root the reusable workflows, pin CI to the monorepo, add desktop CI and releases
- remove surfaces for deleted Homeboy CLI commands and gate command drift
- remove deleted Homeboy CLI commands (db, stack, fleet, api, triage, logs)
- Add Homeboy agent-task mission control
- centralize file editor path handling
- centralize file pin CLI contracts
- centralize log viewer CLI contracts
- split command browser contracts
- split desktop contract tests
- remove legacy CLI CRUD wrappers
- split homeboy cli helpers
- add support for new CLI commands (audit, refactor, supports, undo)
- update Component model with extensions HashMap field
- rename module → extension throughout codebase

### Fixed
- keep extension and desktop releases published and off GitHub latest
- discover the control-plane daemon with daemon ensure-running
- source selected run actions from the single-run read
- preserve pinned tabs when unpin fails
- reconcile pinned tab reloads
- discard stale remote file browser results
- protect unsaved file refresh
- scope sidebar to active project
- use homeboy upgrade for CLI updates
- decode current config model fields
- use status full for workspace discovery
- update audit and capability CLI probes
- modernize mutation CLI arguments
- modernize extension manager CLI commands
- modernize CLI helper command shapes
- update read-only CLI JSON calls
- update remote log pin command
- update ExtensionManifest for grouped capability structure (Closes #2)

## [0.11.3] - 2026-02-13

- fix: show platform extensions with actions in sidebar

## [0.11.2] - 2026-02-10

- Fix extension manifest path to use {id}.json convention (extensions now load in Desktop)
- Add sidebar empty state and section descriptions for extensions

## [0.11.1] - 2026-01-23

### Refactored
- Dead code cleanup

## 0.10.0

- Add snake_case JSON decoding strategy for CLI output compatibility
- Companion change to homeboy CLI 0.16.0 snake_case migration

## 0.9.0

- Refactor extension system
- Revamp configuration handling
- Improve CLI integration

## 0.8.1

- Docs: restructure desktop README and refine extension spec wording
- Docs: update CLI config tree notes and reserve docs directory

## 0.8.0

- Delegate extension discovery/setup/run to CLI; UI loads manifests from CLI-reported paths
- Load platform project types from shared extensions directory (user overrides still supported)
- Remove localEnvironment from project configuration schema and related change detection
- Sync documentation for CLI discovery paths and extension/project-type behavior

## 0.7.3

- Remove legacy Swift CLI sources from repo
- Remove local Xcode archive build artifacts
- Update docs to clarify CLI is standalone Rust project

## 0.7.2

### Improvements
- **CLI Wrapper**: Added `HomeboyCLI` for typed JSON decoding of CLI output (files, logs, db).
- **Remote File Browser**: Refactored `RemoteFileBrowser` file operations to use `homeboy file` commands instead of direct SSH.
- **Database Browser**: Expanded table/query functionality and added delete-row confirmation flow via `homeboy db`.
- **Deployer**: Simplified deploy flow to be CLI-driven and aligned result parsing (source vs remote version fields).

## 0.7.1

### Improvements
- **Xcode Project**: Regenerated Xcode project with updated CLI integration files.
- **CLIInstaller**: Added back for manual CLI installation fallback.
- **LocalEnvironment**: Added to Process directory for environment type handling.

## 0.7.0

This release completes the CLI/Desktop split. The bundled Swift CLI has been removed; the desktop app now uses a standalone Rust CLI installed via Homebrew.

### Breaking Changes
- **CLI Decoupled**: The bundled Swift CLI is removed. Install the CLI separately via `brew tap extra-chill/tap && brew install homeboy`.
- **Config**: Project configuration uses `localEnvironment`.

### New Features
- **CLIBridge**: Added `CLIBridge.swift` for shelling out to external `homeboy` CLI.
- **CLIVersionChecker**: Checks CLI installation status and updates from GitHub releases (1-hour cache).
- **CLI Setup Sheet**: Non-blocking setup sheet on app launch when CLI is not installed.
- **GeneralSettingsTab CLI Status**: Shows CLI version, installation instructions, and upgrade prompts.

### Removed
- **CLIInstaller**: Removed - CLI installation is now via Homebrew.
- **Bundled Swift CLI**: Removed all files in `CLI/` directory (~4500 lines).

## 0.6.3

This release begins the CLI/Desktop split: the CLI is gaining functionality that can be installed/used independently, while still sharing the same configuration directory with the desktop app.

### New Features
- **Logs CLI Command**: Added `homeboy logs` for remote log file operations (list, show, pin, unpin, clear).
- **Component CLI Command**: Added `homeboy component` for managing shared component configurations across projects.
- **SSH Key Manager**: Added `SSHKeyManager` for per-server SSH key file management with Keychain integration.
- **Artifact Version Parser**: Added `ArtifactVersionParser` for detecting versions from build artifacts (ZIP/TAR headers, package.json, plugin headers).
- **Component Configuration**: Added `ComponentConfiguration` as a standalone config type for sharing component definitions across projects.

### Improvements
- **Server CLI Enhancements**: Added `homeboy server key` subcommand for SSH key generation and management.
- **Deployer Version Tracking**: Deployer now tracks three version sources (source, artifact, remote) with improved comparison logic.
- **Project Configuration Refactor**: Simplified `ProjectConfiguration` by extracting component definitions to `ComponentConfiguration`.

### CLI
- Added `LogsCommand.swift` with list, show, pin, unpin, clear subcommands.
- Added `ComponentCommand.swift` with create, show, set, delete, list subcommands.
- Enhanced `ServerCommand.swift` with SSH key management via `key` subcommand.

## 0.6.2

### Improvements
- **Centralized App Paths**: Added `AppPaths` and updated the app + CLI to use it for Application Support locations (projects, servers, extensions, docs, keys, backups).
- **Typed Configuration Change Events**: Replaced NotificationCenter project-change notifications with `ConfigurationObserver` + `ConfigurationChangeType`, and updated observing ViewModels to react only to relevant field changes.
- **Remote Path Normalization**: Added `RemotePathResolver` (plus WordPress-specific helpers) and refactored SSH file/log browsing + extension paths to avoid slash-joining edge cases.
- **Non-Blocking SSH Tunnel Startup**: Updated `SSHTunnelService` to avoid `Thread.sleep` during tunnel establishment and stale tunnel cleanup. (Historical; desktop now uses the standalone CLI for DB access.)

### CLI
- **Deploy Is Now Deploy-Only**: `homeboy deploy` no longer runs `build.sh`; it requires an existing build artifact and deploys via `DeploymentService`. (Historical; deploy behavior is now in the standalone CLI.)
- **Config + Project Type Resolution Cleanup**: CLI commands now use `ConfigurationManager.readProject`/`readServer` and `ProjectTypeManager.shared.resolve(...)` with shared path helpers.

### SSH / Deployment
- **Staged Uploads + Resolver-Based Paths**: `DeploymentService` now stages artifacts under `~/tmp` and uses `RemotePathResolver` for component paths and version-file lookups.

## 0.6.1

### New Features
- **CLI Docs Command**: Added `homeboy self docs [topic...]` to display bundled CLI documentation in the terminal, with optional heading-based filtering.
- **Docs bundling**: CLI docs are embedded into the CLI binary.

### Improvements
- **Configuration Reactivity**: Added directory watchers so the app UI updates available projects/servers when CLI edits JSON configs.
- **Database Browser**: Added Command-click multi-select for tables, bulk protect/add-to-group actions, and a “Regenerate Default Groupings” flow.
- **Deployer Version Checks**: Remote version fetching is throttled and reports per-component parse errors instead of failing the whole refresh.
- **Remote Tools**: Remote file editor shows file size; log viewer browsing is now a modal file browser instead of a collapsible sidebar.
- **UI Components**: Added context menu plumbing to `NativeDataTable`, and replaced tab-bar buttons with gesture-based targets to avoid nested button issues.

## 0.6.0

### New Features
- **Extension CLI Command**: Added `homeboy extension` command for terminal-based extension management and execution.
  - `homeboy extension list [--project <id>]` - List available extensions with optional project compatibility filtering
  - `homeboy extension run <extension-id> [--project <id>] [args...]` - Run CLI extensions locally
- **Generic CLI Runtime Type**: Added `cli` runtime type for extensions, enabling project-type-agnostic CLI execution via command templates.

### Removed
- **Legacy `wpcli` Runtime Type**: Removed the `wpcli` runtime type alias. Extensions should use `cli` runtime type exclusively.
- **Legacy Extension Fields**: Removed `command` and `subcommand` fields from RuntimeConfig. CLI extensions use the `args` field for command templates.

### Refactoring
- **LocalEnvironmentConfig**: Renamed `localDev`/`localCLI` to `localEnvironment` in project configuration with updated field names (`sitePath` instead of legacy `wpCliPath`). Migration support was removed; configs must be updated manually.

### CLI
- Added `ExtensionCommand.swift` with `ExtensionList` and `ExtensionRun` commands for CLI extension execution.
- Extension execution uses project type's command template with variable substitution (`{{sitePath}}`, `{{domain}}`, `{{cliPath}}`, `{{args}}`).

## 0.5.0

### New Features
- **Generic Remote CLI System**: Replaced monolithic `WPCommand.swift` with modular `RemoteCommand.swift` supporting multiple tools (WP-CLI, PM2).
- **Template Rendering**: Added `TemplateRenderer.swift` for flexible command template substitution with `{{variable}}` placeholders.
- **PM2 Command Support**: Added support for running PM2 on Node.js projects via extension-provided CLI tooling.
- **CLI Configuration**: Added `CLIConfig` to project type definitions, enabling per-project-type remote CLI tools.
- **Subtarget Support**: Added `subTargets` computed property to `ProjectConfiguration` for generic subtarget targeting (e.g., multisite sites, environments).

### Refactoring
- **Remote CLI Architecture**: Refactored WP-CLI command to use shared `RemoteCLI.execute()` system with template-based command rendering.
- **Project Type Extensions**: Added `CLIConfig` with tool name, display name, and command template fields to `ProjectTypeDefinition`.

### Bug Fixes
- **DeployerViewModel**: Fixed async capture bug where `errorMessage` was incorrectly captured in `MainActor.run` block.
- **CreateProjectSheet**: Improved project ID auto-generation UX - now triggers on name field blur instead of on every keystroke.
- **ProjectSwitcherView**: Same project ID auto-generation improvement as CreateProjectSheet.
- **RemoteFileBrowserView**: Fixed selection logic for `selectPath` mode to properly handle directory selection.
- **ServersSettingsTab**: Improved validation UI to use `InlineErrorView` component for wp-content validation errors.

### Build
- Added `xcodegen generate` step to `build.sh` to ensure project.yml changes are automatically applied to Xcode project before building.

### Configuration
- Updated `nodejs.json`: Added PM2 CLI configuration with `pm2 {{args}} {{projectId}}` template.
- Updated `wordpress.json`: Added WP-CLI configuration with `cd {{appPath}} && wp {{args}} --url={{targetDomain}}` template.

### CLI
- Replaced standalone `WPCommand.swift` (178 lines) with `RemoteCommand.swift` (291 lines) containing generic `RemoteCLI` enum and tool-specific commands.
- Added `loadProjectTypeDefinition()` helper for loading bundled and user-defined project type definitions in CLI context.

## 0.4.0

### New Features
- **Copyable System**: Add error/warning/console copy system with one-click clipboard access. Includes `AppError`, `AppWarning`, `ConsoleOutput` types, `ContentContext` for metadata, `CopyButton` component, and view variants (`ErrorView`, `WarningView`, `InlineErrorView`, `InlineWarningView`).
- **RemoteFileEditor**: New extension for editing remote files over SSH with backup support, replacing ConfigEditor.
- **RemoteLogViewer**: New extension for viewing/searching remote log files with filtering, replacing DebugLogs.
- **ProjectType System**: Extensible project type definitions via `ProjectTypeManager`. Bundled types (WordPress, Node.js) in `Resources/project-types/`. Each type defines features, default pinned files/logs, and database schema.
- **SSH CLI Command**: Add `homeboy ssh <project> [command]` for interactive shells and single-command execution.
- **DeploymentService**: Dedicated service for SSH deployments with build automation, upload, extraction, and permissions.
- **SchemaResolver**: Database schema resolution for detecting WordPress table prefixes and core table suffixes.

### New Components
- **Grouping System**: `GroupingManager` and `AddToGroupMenu` for managing table groups in Database Browser with project config persistence.
- **NativeDataTable**: Native SwiftUI table system (`NativeDataTable`, `DataTableColumn`, `DataTableConstants`) with sorting, column visibility, and row selection.
- **CreateProjectSheet**: Project creation sheet with type selection and initial configuration.
- **PinnableTabBar**: Tab bar with pinning support for frequently used tables/files.
- **LogContentView**: Log content viewer with syntax highlighting and copy-to-clipboard.
- **CopyableTextView**: Text view with integrated copy button.

### Removed
- **ConfigEditor extension**: Removed `Homeboy/Extensions/ConfigEditor/` (BackupService, ConfigEditorViewModel, ConfigFile, ConfigEditorView).
- **DebugLogs extension**: Removed `Homeboy/Extensions/DebugLogs/` (DebugLogsViewModel, DebugLogsView).
- **WP-CLI Terminal extension**: Removed `Homeboy/Extensions/WPCLITerminal/` (local WP-CLI execution on Local by Flywheel sites). Remote WP-CLI is available via extension-provided CLI tooling.
- **MigrationService**: Removed legacy ExtraChillDesktop migration service.
- **WordPressSiteMap**: Removed in favor of new Database Browser grouping system.

### Refactoring
- **Database Browser**: Complete overhaul with grouping system, native table component, SchemaResolver integration. Major updates to `SiteListView`, `TableDataView`, `QueryEditorView`.
- **Deployer**: Refactored ViewModel and Views with improved version comparison and deployment workflow.
- **Configuration System**: Major updates to `ConfigurationManager`, `ProjectConfiguration`, and `DeployableComponent` with validation, multisite support, and project type integration.
- **SSH Services**: Refactored `RemoteFileBrowser`, `RemoteFileEntry`, and `WordPressSSHExtension` for improved file operations.
- **Extension System**: Updated `ExtensionManager`, `ExtensionManifest`, `ExtensionRunner`, and `ExtensionViewModel`.

### Build
- Switch from ZIP to DMG for macOS distribution (`dist/Homeboy-macOS.dmg`).

### Documentation
- Add `docs/CLI.md` with desktop/CLI integration notes (CLI reference docs now live in the CLI binary via `homeboy self docs`).
- Add `docs/ERROR-HANDLING.md` for Copyable system specification.

## 0.3.0

- App: migrate the codebase from `ExtraChillDesktop/` to the `Homeboy/` app structure.
- CLI: add a bundled Swift CLI (`homeboy`) with argument-parser commands for projects, deployments, WP-CLI, and database access.
- Build: replace tracked build artifacts with a reproducible Release packaging flow that outputs `dist/Homeboy-macOS.zip`.
- Config: introduce project/server-first configuration (separate reusable SSH `ServerConfig` from per-project settings).

## 0.2.0

- Database Browser: add a new sidebar tool for browsing remote databases. (Historical; desktop now uses the standalone CLI for DB access.)
- Database Browser: categorize multisite tables by site (plus Network/Other) via `WordPressSiteMap`, including protected table checks for core WordPress tables.
- Database Browser: add table viewer with pagination, multi-row selection, copy-to-clipboard, and single-row deletion (with confirmation).
- Database Browser: add SQL query mode with results table, row selection, and copy-to-clipboard.
- Core/Database: add `SSHTunnelService` port-forwarding (local 3307 -> remote 3306) and `MySQLService` for listing tables/columns/rows, executing queries, and destructive operations. (Historical; removed as part of the CLI/Desktop split.)

## 0.1.4

- API: extend `User` model with optional `profileUrl` field.

## 0.1.3

- Deployer: console output can now be copied to clipboard (plus icon-only copy/clear controls).
- Deployer: automatically clears component selections after deploy completion/cancel.
- Deployer: build runner now captures remaining process output after termination to avoid UI thread deadlock.
- Deployer: unzip step now also applies `chmod -R 755` to deployed component directory.
- WP-CLI Terminal: terminal and scraper outputs can now be copied to clipboard (with icon-only controls for copy/clear).
- WP-CLI Terminal: process termination now captures remaining output before clearing readability handlers.

## 0.1.2

- Deployer: after a deployment finishes, remote/local versions are reloaded via `refreshVersions()` (previously only re-fetched remote versions).
- Deployer: upload/extract/cleanup now consistently uses `~/tmp/<component>.zip` instead of `/tmp/<component>.zip`.

## 0.1.1

- Added Deployer: component registry, local/remote version comparison, and SSH/SCP-based build+deploy workflow.
- Added SSH tooling: key generation, Keychain/UserDefaults storage, key restoration to disk, and connection testing.
- Updated WP-CLI tooling: Local by Flywheel PHP/MySQL auto-detection, multisite site targeting via `--url`, and a Scraper Tester subtool.
- Updated API contracts: auth responses include refresh expiry and optional avatar URL; newsletter subscribe now posts to `/newsletter/subscribe` with `source`.
- Updated app icon assets.
