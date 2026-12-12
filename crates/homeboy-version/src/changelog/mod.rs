mod bulk;
mod guard;
mod io;
mod range;
mod sections;
mod settings;

pub use bulk::{show, ShowOutput};
pub use guard::{
    detect_manual_changelog_edit, generated_file_mutation_is_authorized,
    generated_file_mutation_is_authorized_for, ChangelogGuardViolation,
};
pub use io::{
    discover_changelog_relative_path, read_component_snapshots, resolve_changelog_path,
    ChangelogSnapshotData, FinalizedReleaseSnapshot, CHANGELOG_CANDIDATES,
    INITIAL_CHANGELOG_CONTENT,
};
pub use range::{
    dependency_changes_at_tag, deployment_changes, read_changelog_at_ref, show_range,
    DeploymentChanges, ShowRangeOutput,
};
pub use sections::{
    append_to_finalized_section, count_unreleased_entries, entries_in_range,
    get_latest_finalized_version, render_entries_markdown, ChangelogEntry,
};
// Reached only by this crate's own `version` module (the bump/finalize path).
// Kept at `pub(crate)` so `changelog::…` call sites still resolve while the
// functions stay subject to rustc's dead-code analysis.
pub(crate) use sections::{finalize_next_section, finalize_with_generated_entries};
pub use settings::{resolve_effective_settings, EffectiveChangelogSettings};
