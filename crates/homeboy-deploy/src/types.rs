use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use homeboy_core::artifact_inputs::ResolvedArtifactInput;
use homeboy_core::component::Component;
use homeboy_core::config;
use homeboy_core::error::Result;
use homeboy_core::git::output_optional;
use homeboy_core::paths as base_path;
use homeboy_core::project::Project;
use homeboy_engine_primitives::phase_timing::{PhaseTimer, PhaseTimingReport};

use super::path_roots::resolve_effective_remote_path;

/// A caller-owned source resolution reused across project targets.
///
/// The deployer still applies each project's remote-path and override binding,
/// but never re-resolves the source checkout after a release has accepted it.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PreparedDeployProjection {
    pub components: BTreeMap<String, Component>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane: Option<DeployControlPlaneLineage>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DeployControlPlaneLineage {
    pub mission_id: String,
    pub release_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_component_id: Option<String>,
}

/// Parse bulk component IDs from a JSON spec.
pub fn parse_bulk_component_ids(json_spec: &str) -> Result<Vec<String>> {
    let input = config::parse_bulk_ids(json_spec)?;
    Ok(input.component_ids)
}

pub(crate) struct DeployResult {
    pub(crate) success: bool,
    pub(crate) exit_code: i32,
    pub(crate) error: Option<String>,
    pub(crate) effect: Option<DeployEffect>,
    /// Remote steps (transfer, install, permissions, verify) timed by the strategy.
    pub(crate) phase_timings: PhaseTimer,
    /// Non-fatal conditions the remote install reported (for example a
    /// release-layout fallback). Surfaced as component deploy warnings.
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeployEffect {
    pub(crate) remote_path: String,
    pub(crate) artifact_path: Option<String>,
    pub(crate) verified: bool,
}

impl DeployResult {
    pub(super) fn success(exit_code: i32) -> Self {
        Self {
            success: true,
            exit_code,
            error: None,
            effect: None,
            phase_timings: PhaseTimer::new(),
            warnings: Vec::new(),
        }
    }

    pub(super) fn failure(exit_code: i32, error: String) -> Self {
        Self {
            success: false,
            exit_code,
            error: Some(error),
            effect: None,
            phase_timings: PhaseTimer::new(),
            warnings: Vec::new(),
        }
    }

    pub(super) fn with_effect(mut self, effect: DeployEffect) -> Self {
        self.effect = Some(effect);
        self
    }

    pub(super) fn with_phase_timings(mut self, timer: PhaseTimer) -> Self {
        self.phase_timings = timer;
        self
    }

    pub(super) fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings.extend(warnings);
        self
    }
}

#[cfg_attr(test, derive(Default))]
#[derive(Clone)]
pub struct DeployConfig {
    pub component_ids: Vec<String>,
    pub all: bool,
    pub outdated: bool,
    pub behind_upstream: bool,
    pub dry_run: bool,
    /// Export exact-ref preview packages without checking the install route.
    pub package_only: bool,
    pub check: bool,
    pub force: bool,
    /// Skip build if artifact already exists (used by release --deploy)
    pub skip_build: bool,
    /// Keep build dependencies (skip cleanup even when auto_cleanup is enabled)
    pub keep_deps: bool,
    /// Skip dependency hydration before building an exact-ref checkout.
    pub skip_deps_hydration: bool,
    /// Assert expected version before deploying (abort if mismatch)
    pub expected_version: Option<String>,
    /// Skip auto-pulling latest changes before deploy
    pub no_pull: bool,
    /// Permit a local build from a checkout known to be behind its upstream.
    pub allow_stale_source: bool,
    /// Permit a local build whose semantic version is older than the deployed version.
    pub allow_downgrade: bool,
    /// Deploy from current branch HEAD instead of latest tag
    pub head: bool,
    /// Resolve and deploy this Git ref from each component's declared repository.
    pub requested_ref: Option<String>,
    /// Exact Git refs keyed by component ID for a multi-ref release set.
    pub requested_refs: BTreeMap<String, String>,
    /// Immutable commits accepted during release-set preflight, keyed by component ID.
    pub resolved_refs: BTreeMap<String, String>,
    /// Effective project attachment paths accepted during release-set preflight.
    pub preflighted_source_paths: BTreeMap<String, String>,
    /// Effective component configuration identities accepted during release-set preflight.
    pub preflighted_component_identities: BTreeMap<String, String>,
    /// Release assets a release set pins, keyed by component ID. A pinned
    /// component deploys exactly this tag's asset, and deploy refuses before
    /// any remote write when the published bytes no longer match.
    pub pinned_release_assets: BTreeMap<String, PinnedReleaseAsset>,
    /// Caller-prepared source components, retained while deploying each project target.
    pub prepared_projection: Option<PreparedDeployProjection>,
    /// Force tag-based deploy, ignoring any reusable build artifacts
    pub tagged: bool,
    /// An immutable artifact prepared by an upstream workflow.
    pub prepared_artifact: Option<PreparedDeployArtifact>,
    /// Resume a durable multi-target deploy run after exact identity validation.
    pub resume_run_id: Option<String>,
    /// Maximum number of project targets applied concurrently.
    pub max_concurrency: usize,
    /// Explicitly select which deliverable a dual-deliverable component deploys.
    ///
    /// `None` infers the route from project target configuration. An explicit
    /// value is an operator decision and is never re-decided (#12853).
    pub target: Option<crate::route::DeployTarget>,
}

impl DeployConfig {
    /// Build the common status/check configuration: inspect every component,
    /// avoid mutating local checkouts, and compare the current HEAD.
    pub(crate) fn check_all_no_pull_head() -> Self {
        Self {
            component_ids: vec![],
            all: true,
            outdated: false,
            behind_upstream: false,
            dry_run: false,
            package_only: false,
            check: true,
            force: false,
            skip_build: true,
            keep_deps: false,
            skip_deps_hydration: false,
            expected_version: None,
            no_pull: true,
            allow_stale_source: false,
            allow_downgrade: false,
            head: true,
            requested_ref: None,
            requested_refs: BTreeMap::new(),
            resolved_refs: BTreeMap::new(),
            preflighted_source_paths: BTreeMap::new(),
            preflighted_component_identities: BTreeMap::new(),
            pinned_release_assets: BTreeMap::new(),
            prepared_projection: None,
            tagged: false,
            prepared_artifact: None,
            resume_run_id: None,
            max_concurrency: 1,
            target: None,
        }
    }
}

impl DeployConfig {
    pub fn requested_ref_for(&self, component_id: &str) -> Option<&str> {
        self.requested_refs
            .get(component_id)
            .map(String::as_str)
            .or(self.requested_ref.as_deref())
    }

    pub fn resolved_ref_for(&self, component_id: &str) -> Option<&str> {
        self.resolved_refs.get(component_id).map(String::as_str)
    }

    pub(crate) fn has_requested_refs(&self) -> bool {
        self.requested_ref.is_some() || !self.requested_refs.is_empty()
    }

    pub(crate) fn pinned_release_asset(&self, component_id: &str) -> Option<&PinnedReleaseAsset> {
        self.pinned_release_assets.get(component_id)
    }
}

/// One release asset a release set pins: the tag, the version it embeds, and
/// the exact published bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedReleaseAsset {
    pub tag: String,
    pub version: Option<String>,
    pub name: String,
    pub sha256: String,
}

impl PinnedReleaseAsset {
    /// The pin a release-set entry declares, when it pins a release asset.
    pub fn from_release_set_entry(
        entry: &homeboy_core::release_set::ReleaseSetComponent,
    ) -> Option<Self> {
        let artifact = entry.artifact.as_ref()?;
        Some(Self {
            tag: entry.requested_ref.clone(),
            version: entry.version.clone(),
            name: artifact.name.clone(),
            sha256: artifact.sha256.clone(),
        })
    }

    /// The release-set entry that pins this resolved asset.
    pub(crate) fn release_set_entry(
        component_id: &str,
        artifact: &homeboy_core::git::release_download::ReleaseArtifact,
        version: Option<String>,
    ) -> homeboy_core::release_set::ReleaseSetComponent {
        homeboy_core::release_set::ReleaseSetComponent {
            id: component_id.to_string(),
            requested_ref: artifact.tag.clone(),
            required: true,
            version,
            artifact: Some(homeboy_core::release_set::ReleaseSetArtifact {
                name: artifact.name.clone(),
                sha256: artifact.sha256.clone(),
            }),
        }
    }

    /// Refuse a resolved asset that is not the pinned one.
    pub(crate) fn verify(
        &self,
        component_id: &str,
        artifact: &homeboy_core::git::release_download::ReleaseArtifact,
    ) -> Result<()> {
        if artifact.tag == self.tag
            && artifact.name == self.name
            && artifact.sha256.eq_ignore_ascii_case(&self.sha256)
        {
            return Ok(());
        }
        Err(homeboy_core::error::Error::validation_invalid_argument(
            "release_set",
            format!(
                "Release asset for component '{component_id}' no longer matches the release set: expected {}/{} sha256 {}, resolved {}/{} sha256 {}",
                self.tag, self.name, self.sha256, artifact.tag, artifact.name, artifact.sha256
            ),
            Some(component_id.to_string()),
            Some(vec![
                "Re-plan with `homeboy deploy <project> --outdated --dry-run --emit-release-set <path>` and gate the new set".to_string(),
            ]),
        ))
    }
}

/// A durable, pre-built payload supplied by an upstream workflow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreparedDeployArtifact {
    pub component_id: String,
    pub path: String,
    pub durable_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub version: String,
    pub tag: String,
    pub source_commit: String,
}

impl PreparedDeployArtifact {
    pub(crate) fn effective_path(&self) -> &str {
        &self.durable_path
    }

    pub(crate) fn validate(
        &self,
        component_id: &str,
        expected_version: Option<&str>,
    ) -> Result<()> {
        if self.component_id != component_id {
            return Err(homeboy_core::error::Error::validation_invalid_argument(
                "prepared_artifact.component_id",
                format!(
                    "Prepared artifact is for '{}' rather than '{}'",
                    self.component_id, component_id
                ),
                None,
                None,
            ));
        }
        if let Some(expected_version) = expected_version {
            if self.tag.trim().is_empty() || self.source_commit.trim().is_empty() {
                return Err(homeboy_core::error::Error::validation_invalid_argument(
                    "prepared_artifact",
                    "Version-pinned prepared artifacts require a recorded ref and source commit",
                    None,
                    None,
                ));
            }
            if expected_version != self.version {
                return Err(homeboy_core::error::Error::validation_invalid_argument(
                    "prepared_artifact.version",
                    format!(
                        "Prepared artifact version '{}' does not match expected version '{}'",
                        self.version, expected_version
                    ),
                    None,
                    None,
                ));
            }
        }

        let path = Path::new(self.effective_path());
        let metadata = fs::metadata(path).map_err(|error| {
            homeboy_core::error::Error::internal_io(
                format!(
                    "Prepared artifact '{}' is unavailable: {}",
                    path.display(),
                    error
                ),
                Some(path.display().to_string()),
            )
        })?;
        if !metadata.is_file() {
            return Err(homeboy_core::error::Error::validation_invalid_argument(
                "prepared_artifact.durable_path",
                format!("Prepared artifact '{}' is not a file", path.display()),
                Some(path.display().to_string()),
                None,
            ));
        }
        if metadata.len() != self.size_bytes {
            return Err(homeboy_core::error::Error::validation_invalid_argument(
                "prepared_artifact.size_bytes",
                format!(
                    "Prepared artifact size changed: expected {}, found {}",
                    self.size_bytes,
                    metadata.len()
                ),
                Some(path.display().to_string()),
                None,
            ));
        }
        let actual_sha256 = sha256_file(path)?;
        if actual_sha256 != self.sha256 {
            return Err(homeboy_core::error::Error::validation_invalid_argument(
                "prepared_artifact.sha256",
                format!(
                    "Prepared artifact SHA-256 changed: expected {}, found {}",
                    self.sha256, actual_sha256
                ),
                Some(path.display().to_string()),
                None,
            ));
        }
        Ok(())
    }

    /// An exact ref can reuse a prepared artifact only when its immutable source
    /// identity was recorded at that same commit.
    pub(crate) fn validate_exact_source(
        &self,
        component_id: &str,
        expected_version: Option<&str>,
        resolved_sha: &str,
    ) -> Result<()> {
        self.validate(component_id, expected_version)?;
        if self.source_commit != resolved_sha {
            return Err(homeboy_core::error::Error::validation_invalid_argument(
                "prepared_artifact.source_commit",
                format!(
                    "Prepared artifact source commit '{}' does not match exact ref commit '{}'",
                    self.source_commit, resolved_sha
                ),
                None,
                None,
            ));
        }
        Ok(())
    }
}

pub use homeboy_engine_primitives::content_hash::sha256_file;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeployArtifactSource {
    ReleaseAsset,
    LocalBuild,
    Prepared,
}

/// Where the payload that was deployed actually came from.
///
/// Unlike [`DeployArtifactSource`] (which only distinguishes a downloaded release
/// asset from a local build for artifact strategies), this covers every deploy
/// strategy so the deploy result is explicit and consistent about build provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BuildSource {
    /// A fresh build ran locally against the checked-out source tree.
    FreshBuild,
    /// An existing local build artifact was reused without rebuilding (`--skip-build`).
    ReusedArtifact,
    /// A prebuilt release asset was downloaded instead of building locally.
    DownloadedRelease,
    /// A durable artifact supplied by an upstream workflow.
    PreparedArtifact,
    /// Committed source was pushed directly via the `git` deploy strategy.
    GitPush,
    /// Source files were copied directly via the `file` deploy strategy.
    FileCopy,
    /// The host applies the selected release without a local payload.
    HostCommand,
}

/// The deploy lifecycle phase in which the reported build ran.
///
/// A payload can be built during lifecycle preparation, then transferred by the
/// deploy phase as a prepared artifact. Keeping this distinct from `source`
/// makes both facts visible without treating the transfer as a skipped build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub(crate) enum BuildPhase {
    /// The deploy phase built the payload directly.
    Deploy,
    /// Lifecycle payload preparation built the payload before deploy transfer.
    PayloadPreparation,
    /// No build ran in this deploy lifecycle.
    NotRun,
    /// The phase was not recorded by an older persisted result.
    #[default]
    Unknown,
}

/// Content identity of a deployed artifact file, so stale artifacts are detectable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ArtifactIdentity {
    /// Path to the artifact that was deployed.
    pub(crate) path: String,
    /// Size of the artifact in bytes (absent for directory artifacts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size_bytes: Option<u64>,
    /// SHA-256 of the artifact contents (best-effort; absent for directories).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<String>,
    /// Last-modified time of the artifact, in seconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) modified_unix: Option<i64>,
}

/// Explicit, strategy-complete build provenance for a single component deploy.
///
/// Answers, for every deploy and regardless of strategy: which source/ref produced
/// the payload, whether a fresh build actually ran, whether the built source tree
/// was dirty, and the identity of the artifact that shipped. This makes the
/// otherwise-implicit "working tree vs. committed ref vs. reused artifact" choice
/// explicit so stale artifacts cannot ship unnoticed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BuildProvenance {
    /// Where the deployed payload came from.
    pub(crate) source: BuildSource,
    /// The lifecycle phase in which a build ran. Older persisted provenance did
    /// not include a phase and deserializes as `unknown`.
    #[serde(default)]
    pub(crate) phase: BuildPhase,
    /// Whether a fresh build ran for this deploy (vs. a reused or downloaded
    /// artifact, or a strategy that ships source directly). When the source is
    /// `prepared_artifact`, `phase` distinguishes an upstream preparation build
    /// from an externally supplied artifact.
    pub(crate) build_ran: bool,
    /// The git ref the payload was built/deployed from (tag, or `"<branch> (HEAD)"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) built_from_ref: Option<String>,
    /// The commit (HEAD) of the source tree the payload was built/deployed from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) built_from_commit: Option<String>,
    /// Whether the built source tree had uncommitted changes (excluding generated
    /// build artifacts). `None` when not applicable (e.g. a downloaded release).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) working_tree_dirty: Option<bool>,
    /// Identity of the deployed artifact, when the strategy produces an artifact file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_identity: Option<ArtifactIdentity>,
}

/// The proof that satisfied a project deployment provenance policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DeploymentProvenanceEvidence {
    pub(crate) policy: String,
    pub(crate) kind: String,
    pub(crate) resolved_sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requested_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) forge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<String>,
}

// DeployReason and ComponentStatus live in homeboy-core's `release_state` so
// core's project/context status mechanics can reference them without a
// cycle. Re-exported here so the deploy/release code keeps its paths.
pub use homeboy_core::release_state::ComponentStatus;
pub(crate) use homeboy_core::release_state::DeployReason;

/// Compare the configured source version with the version observed on the target.
///
/// This deliberately describes deployment health only. Callers may layer source
/// freshness checks on top when both versions identify the same deployed release.
pub fn compare_deployed_versions(
    local_version: Option<&str>,
    remote_version: Option<&str>,
) -> ComponentStatus {
    match (local_version, remote_version) {
        (Some(local), Some(remote)) if local == remote => ComponentStatus::UpToDate,
        (Some(local), Some(remote)) => {
            let parse = |version: &str| semver::Version::parse(version.trim_start_matches('v'));
            match (parse(local), parse(remote)) {
                (Ok(local), Ok(remote)) if local > remote => ComponentStatus::NeedsUpdate,
                (Ok(local), Ok(remote)) if local < remote => ComponentStatus::BehindRemote,
                (Ok(_), Ok(_)) => ComponentStatus::UpToDate,
                _ => ComponentStatus::Unknown,
            }
        }
        _ => ComponentStatus::Unknown,
    }
}

// ReleaseState, ReleaseStateStatus, ReleaseStateBuckets moved DOWN to
// homeboy-core's `release_state` (see the DeployReason/ComponentStatus note above).
pub(crate) use homeboy_core::release_state::ReleaseStateBuckets;
pub use homeboy_core::release_state::{ReleaseState, ReleaseStateStatus};

/// Bounded, portable evidence from a local/remote tree comparison.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ContentManifestComparison {
    pub(crate) algorithm: String,
    pub(crate) scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provenance: Option<ContentManifestProvenance>,
    pub(crate) local_digest: Option<String>,
    pub(crate) remote_digest: Option<String>,
    pub(crate) status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) differences: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostic: Option<String>,
}

/// The immutable payload identity used as the local side of a content comparison.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ContentManifestProvenance {
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_commit: Option<String>,
}

/// A declared version target and the path from which that version was observed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VersionSource {
    pub(crate) file: String,
    pub(crate) path: String,
}

/// The local file a component's version is read from.
///
/// This and `artifact_version_source` live in deploy because they return deploy
/// types and only deploy calls them (#11144). Local source keeps the shared canonical-target policy; artifacts select their
/// explicitly mapped shipped targets below.
pub(crate) fn local_version_source(component: &Component) -> Option<VersionSource> {
    let target = homeboy_version::version::canonical_version_target(component)?;
    Some(VersionSource {
        file: target.file.clone(),
        path: homeboy_version::version::resolve_version_file_path(
            &component.local_path,
            &target.file,
        ),
    })
}

/// The path a component's version is read from inside a built artifact.
pub(crate) fn artifact_version_source(component: &Component) -> Option<VersionSource> {
    let target = artifact_version_targets(component).next()?;
    let file = target
        .artifact_path
        .clone()
        .unwrap_or_else(|| target.file.clone());
    Some(VersionSource {
        path: file.clone(),
        file,
    })
}

/// Version targets that describe files carried by a deploy artifact.
///
/// An explicit `artifact_path` maps a source version target to its shipped
/// location. Once a component declares such mappings, repository-only targets
/// are not archive requirements. Components without mappings validate every
/// declared target, including single-package npm
/// artifacts.
pub(crate) fn artifact_version_targets(
    component: &Component,
) -> impl Iterator<Item = &homeboy_core::component::VersionTarget> {
    let targets = component.version_targets.as_deref().unwrap_or_default();
    let has_artifact_paths = targets.iter().any(|target| target.artifact_path.is_some());

    targets
        .iter()
        .filter(move |target| !has_artifact_paths || target.artifact_path.is_some())
}

/// Version-target provenance for deploy output. Every populated source follows
/// the component-wide all-targets-must-match policy.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct VersionSources {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) local: Option<VersionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact: Option<VersionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) remote: Option<VersionSource>,
}

/// Machine-readable cause of a `status: "skipped"` result, so consumers gate
/// on a code instead of parsing warning prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The component's deploy config cannot be resolved: a missing extension,
    /// an artifact-pattern conflict, an absent checkout with no release
    /// fallback, or otherwise invalid config. Fails the run.
    Misconfigured,
    /// The component's source could not be reached on this host right now
    /// (network, rate limit, remote I/O). The config itself may be valid.
    Unavailable,
    /// The attachment has no artifact or deploy strategy. Informational only.
    NotDeployable,
}

impl SkipReason {
    /// Classify the error that made a component unresolvable.
    pub(crate) fn from_error(error: &homeboy_core::error::Error) -> Self {
        use homeboy_core::error::ErrorCode;
        match error.code {
            ErrorCode::ConfigMissingKey
            | ErrorCode::ConfigInvalidJson
            | ErrorCode::ConfigInvalidValue
            | ErrorCode::ConfigIdCollision
            | ErrorCode::ValidationMissingArgument
            | ErrorCode::ValidationInvalidArgument
            | ErrorCode::ValidationInvalidJson
            | ErrorCode::ValidationMultipleErrors
            | ErrorCode::ComponentNotFound
            | ErrorCode::ComponentNotAttached
            | ErrorCode::ExtensionNotFound
            | ErrorCode::ExtensionUnsupported => Self::Misconfigured,
            _ => Self::Unavailable,
        }
    }
}

/// Result for a single component deployment.
#[derive(Debug, Clone, Serialize, Deserialize)]

pub struct ComponentDeployResult {
    pub id: String,
    pub(crate) status: String,
    /// Set exactly when `status` is `skipped`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) skip_reason: Option<SkipReason>,
    /// Operator-facing detail for `skip_reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) skip_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deploy_reason: Option<DeployReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) component_status: Option<ComponentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content_manifest: Option<ContentManifestComparison>,
    pub(crate) local_version: Option<String>,
    pub(crate) remote_version: Option<String>,
    /// Version installed on the target before this deploy; null for a fresh
    /// install, an unknown version, or a result that is not a deploy/plan.
    #[serde(default)]
    pub(crate) previous_version: Option<String>,
    /// Changelog entries shipped by this deploy: versions in
    /// `(previous_version, local_version]`, newest first, read at the deployed ref.
    #[serde(default)]
    pub(crate) changes: Vec<homeboy_version::changelog::ChangelogEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) version_sources: Option<VersionSources>,
    pub(crate) local_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) git_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) git_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) is_worktree: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) behind_upstream: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
    pub(crate) error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_path_conflict: Option<homeboy_core::project::RemotePathConflict>,
    pub(crate) artifact_path: Option<String>,
    /// Build cache key, or the package digest for a non-cacheable preview payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_source: Option<DeployArtifactSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) artifact_inputs: Vec<ResolvedArtifactInput>,
    pub(crate) remote_path: Option<String>,
    pub(crate) build_exit_code: Option<i32>,
    pub(crate) deploy_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) release_state: Option<ReleaseState>,
    /// The git ref (tag or branch) that was built and deployed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deployed_ref: Option<String>,
    /// Operator-provided exact source selector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_ref: Option<String>,
    /// Immutable commit selected before packaging.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_sha: Option<String>,
    /// Declared repository used to resolve the requested ref.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Whether exact-ref identity came from the checkout or its configured remote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resolution_mode: Option<String>,
    /// Explicit build provenance: source/ref, whether a fresh build ran, and the
    /// identity of the artifact that shipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) build_provenance: Option<BuildProvenance>,
    /// Identity of an upstream-prepared artifact, when used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prepared_artifact: Option<PreparedDeployArtifact>,
    /// Project policy proof that authorized this component's source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deployment_provenance: Option<DeploymentProvenanceEvidence>,
    /// Extension-owned structured provider result (version, gates, rollback,
    /// and remediation evidence). Core preserves it without interpreting it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deployment_provider: Option<serde_json::Value>,
    /// Ordered per-phase durations for this component (source, build, package,
    /// transfer, install, permissions, verify, hooks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phase_timings: Option<PhaseTimingReport>,
    /// Outcome of every `post:deploy` hook that ran for this component. Hooks
    /// are non-fatal, so this is the only record of what they did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) post_deploy_hooks: Vec<PostDeployHookEvidence>,
}

/// Bounded evidence for one `post:deploy` hook command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PostDeployHookEvidence {
    /// First line of the command, truncated (hooks can be long heredocs).
    pub command: String,
    pub success: bool,
    pub exit_code: i32,
    /// Tail of combined stdout and stderr.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
}

impl PostDeployHookEvidence {
    const COMMAND_CHARS: usize = 160;
    const OUTPUT_CHARS: usize = 2000;

    pub(crate) fn from_result(result: &homeboy_core::engine::hooks::HookCommandResult) -> Self {
        let first_line = result.command.lines().next().unwrap_or_default();
        let mut command: String = first_line.chars().take(Self::COMMAND_CHARS).collect();
        if command.len() < result.command.trim_end().len() {
            command.push_str(" …");
        }
        let combined = [result.stdout.trim(), result.stderr.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let skip = combined.chars().count().saturating_sub(Self::OUTPUT_CHARS);
        let output = if skip > 0 {
            format!("…{}", combined.chars().skip(skip).collect::<String>())
        } else {
            combined
        };
        Self {
            command,
            success: result.success,
            exit_code: result.exit_code,
            output,
        }
    }
}

impl ComponentDeployResult {
    /// Block only proven downgrades, regardless of payload source or --force.
    pub(crate) fn validate_version_downgrade(mut self, config: &DeployConfig) -> Self {
        if !config.allow_downgrade
            && compare_deployed_versions(
                self.local_version.as_deref(),
                self.remote_version.as_deref(),
            ) == ComponentStatus::BehindRemote
        {
            self.status = "failed".to_string();
            self.error_code = Some("deploy.version_downgrade".to_string());
            self.error = Some(format!(
                "Refusing version downgrade from remote {} to local {}; use --allow-downgrade for an intentional rollback",
                self.remote_version.as_deref().unwrap(),
                self.local_version.as_deref().unwrap(),
            ));
        }
        self
    }

    pub(super) fn new(component: &Component, base_path: &str) -> Self {
        Self {
            id: component.id.clone(),
            status: String::new(),
            skip_reason: None,
            skip_detail: None,
            deploy_reason: None,
            component_status: None,
            content_manifest: None,
            local_version: None,
            remote_version: None,
            previous_version: None,
            changes: Vec::new(),
            version_sources: None,
            local_path: Some(component.local_path.clone()),
            git_branch: None,
            git_head: None,
            upstream_branch: None,
            upstream_head: None,
            is_worktree: None,
            behind_upstream: None,
            warnings: Vec::new(),
            error: None,
            error_code: None,
            remote_path_conflict: None,
            artifact_path: component.build_artifact.clone(),
            content_key: None,
            artifact_source: None,
            artifact_inputs: Vec::new(),
            remote_path: base_path::join_remote_path(Some(base_path), &component.remote_path).ok(),
            build_exit_code: None,
            deploy_exit_code: None,
            release_state: None,
            deployed_ref: None,
            requested_ref: None,
            resolved_sha: None,
            source: None,
            resolution_mode: None,
            build_provenance: None,
            prepared_artifact: None,
            deployment_provenance: None,
            deployment_provider: None,
            phase_timings: None,
            post_deploy_hooks: Vec::new(),
        }
    }

    pub(super) fn new_for_project(
        component: &Component,
        project: &Project,
        base_path: &str,
    ) -> Self {
        let mut result = Self::new(component, base_path);
        result.remote_path = resolve_effective_remote_path(project, component, base_path).ok();
        result
    }

    /// Shorthand for the common failure pattern: status="failed" + versions + error.
    pub(super) fn failed(
        component: &Component,
        base_path: &str,
        local_version: Option<String>,
        remote_version: Option<String>,
        error: String,
    ) -> Self {
        Self::new(component, base_path)
            .with_status("failed")
            .with_versions(local_version, remote_version)
            .with_error(error)
    }

    /// A release asset was required but could not be resolved. `skip_reason`
    /// remains reserved for skipped rows; preserve the original code here.
    pub(super) fn with_release_asset_failure(mut self, error: &homeboy_core::error::Error) -> Self {
        self.status = "failed".to_string();
        self.artifact_source = Some(DeployArtifactSource::ReleaseAsset);
        self.artifact_path = None;
        self.error_code = Some(error.code.as_str().to_string());
        self.error = Some(error.message.clone());
        self.warnings
            .push(super::content_manifest::diagnostic_text(error));
        self
    }

    pub(super) fn applied_unverified(
        component: &Component,
        base_path: &str,
        local_version: Option<String>,
        remote_version: Option<String>,
        error: String,
    ) -> Self {
        Self::new(component, base_path)
            .with_status("applied_unverified")
            .with_versions(local_version, remote_version)
            .with_error(error)
    }

    pub(super) fn with_status(mut self, status: &str) -> Self {
        self.status = status.to_string();
        self
    }

    /// A component that was neither compared nor deployed, with its cause.
    pub(super) fn skipped(mut self, reason: SkipReason, detail: &str) -> Self {
        self.status = "skipped".to_string();
        self.skip_reason = Some(reason);
        self.skip_detail = Some(detail.to_string());
        self.warnings.push(format!("skipped: {detail}"));
        self
    }

    pub(super) fn with_versions(mut self, local: Option<String>, remote: Option<String>) -> Self {
        self.local_version = local;
        self.remote_version = remote;
        self
    }

    /// Record the version this deploy started from and the changelog entries it
    /// ships, read from the selected artifact for checkout-less components or
    /// at the result's `deployed_ref`. Never fails the deploy: an unavailable
    /// changelog leaves `changes` empty and adds a warning.
    pub(crate) fn with_deployment_log(
        mut self,
        component: &Component,
        previous_version: Option<String>,
        artifact_path: Option<&Path>,
    ) -> Self {
        // `deployed_ref` is a provenance label (`v1.2.0 (abc1234)`,
        // `main (HEAD)`); its first token is the git ref itself.
        let git_ref = self
            .deployed_ref
            .as_deref()
            .and_then(|label| label.split_whitespace().next());
        let log = homeboy_version::changelog::deployment_changes(
            component,
            previous_version.as_deref(),
            self.local_version.as_deref(),
            git_ref,
            artifact_path,
        );
        self.previous_version = previous_version;
        self.changes = log.changes;
        self.warnings.extend(log.warning);
        self
    }

    pub(super) fn with_error(mut self, error: String) -> Self {
        self.error = Some(error);
        self
    }

    /// Set the component's phase timings; an empty report is omitted.
    /// Record `post:deploy` hook outcomes; a failed hook becomes a warning so
    /// a non-fatal failure is never silent.
    pub(crate) fn with_post_deploy_hooks(mut self, hooks: Vec<PostDeployHookEvidence>) -> Self {
        for hook in hooks.iter().filter(|hook| !hook.success) {
            self.warnings.push(format!(
                "post:deploy hook failed (exit {}): {}",
                hook.exit_code, hook.command
            ));
        }
        self.post_deploy_hooks = hooks;
        self
    }

    pub(super) fn with_phase_timings(mut self, report: PhaseTimingReport) -> Self {
        self.phase_timings = (!report.is_empty()).then_some(report);
        self
    }

    /// Append install-reported warnings (for example a release-layout fallback).
    pub(super) fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings.extend(warnings);
        self
    }

    pub(super) fn with_build_exit_code(mut self, code: Option<i32>) -> Self {
        self.build_exit_code = code;
        self
    }

    pub(super) fn with_deploy_exit_code(mut self, code: Option<i32>) -> Self {
        self.deploy_exit_code = code;
        self
    }

    pub(super) fn with_artifact_path(mut self, path: Option<String>) -> Self {
        self.artifact_path = path;
        self
    }

    pub(super) fn with_artifact_source(mut self, source: DeployArtifactSource) -> Self {
        self.artifact_source = Some(source);
        self
    }

    pub(super) fn with_prepared_artifact(mut self, artifact: PreparedDeployArtifact) -> Self {
        self.prepared_artifact = Some(artifact);
        self
    }

    pub(super) fn with_component_status(mut self, status: ComponentStatus) -> Self {
        self.component_status = Some(status);
        self
    }

    pub(super) fn with_content_manifest(mut self, manifest: ContentManifestComparison) -> Self {
        self.content_manifest = Some(manifest);
        self
    }

    pub(super) fn with_remote_path(mut self, path: String) -> Self {
        self.remote_path = Some(path);
        self
    }

    pub(super) fn with_artifact_inputs(mut self, inputs: Vec<ResolvedArtifactInput>) -> Self {
        self.artifact_inputs = inputs;
        self
    }

    pub(super) fn with_release_state(mut self, state: ReleaseState) -> Self {
        self.release_state = Some(state);
        self
    }

    pub(super) fn with_deployed_ref(mut self, git_ref: String) -> Self {
        self.deployed_ref = Some(git_ref);
        self
    }

    pub(super) fn with_exact_ref_identity(
        mut self,
        requested_ref: &str,
        resolved_sha: &str,
        source: &str,
        resolution_mode: &str,
    ) -> Self {
        self.requested_ref = Some(requested_ref.to_string());
        self.resolved_sha = Some(resolved_sha.to_string());
        self.source = Some(source.to_string());
        self.resolution_mode = Some(resolution_mode.to_string());
        self.deployed_ref = Some(requested_ref.to_string());
        self.git_head = Some(resolved_sha.to_string());
        self.local_path = Some(source.to_string());
        self
    }

    pub(super) fn with_build_provenance(mut self, provenance: BuildProvenance) -> Self {
        self.build_provenance = Some(provenance);
        self
    }

    pub(super) fn with_deployment_provenance(
        mut self,
        evidence: DeploymentProvenanceEvidence,
    ) -> Self {
        self.deployment_provenance = Some(evidence);
        self
    }

    pub(super) fn with_source_identity(mut self, component: &Component, head_deploy: bool) -> Self {
        let path = Path::new(&component.local_path);
        self.local_path = Some(component.local_path.clone());
        self.git_branch = output_optional(path, &["branch", "--show-current"]);
        self.git_head = output_optional(path, &["rev-parse", "HEAD"]);
        self.upstream_branch = output_optional(path, &["rev-parse", "--abbrev-ref", "@{upstream}"])
            .or_else(|| homeboy_core::git::default_remote_branch(path));
        self.upstream_head = self
            .upstream_branch
            .as_deref()
            .and_then(|upstream| output_optional(path, &["rev-parse", upstream]));
        self.is_worktree = detect_linked_worktree(path);
        self.behind_upstream = self
            .upstream_branch
            .as_deref()
            .and_then(|upstream| {
                output_optional(
                    path,
                    &[
                        "rev-list",
                        "--left-only",
                        "--count",
                        &format!("{upstream}...HEAD"),
                    ],
                )
            })
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|count| *count > 0);

        if self.git_head.is_some() && self.git_branch.is_none() {
            self.warnings.push(
                "configured_source_detached: source checkout is detached; deploy readiness is comparing against the remote default branch"
                    .to_string(),
            );
        }

        if head_deploy && self.is_worktree == Some(true) {
            self.warnings.push(
                "--head deploy will use a non-primary git worktree; confirm this is the intended source checkout"
                    .to_string(),
            );
        }

        if let Some(count) = self.behind_upstream {
            self.warnings.push(format!(
                "configured_source_behind_upstream: source checkout is {count} commit(s) behind {}",
                self.upstream_branch.as_deref().unwrap_or("upstream")
            ));
        }

        self
    }
}

fn detect_linked_worktree(path: &Path) -> Option<bool> {
    let git_dir = output_optional(path, &["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let common_dir = homeboy_core::git::git_common_dir(path, None).ok()?;
    Some(Path::new(&git_dir).canonicalize().ok()? != common_dir)
}

#[cfg(test)]
mod tests {
    use super::{
        artifact_version_source, compare_deployed_versions, ComponentDeployResult, ComponentStatus,
        DeployConfig, DeploymentProvenanceEvidence, PreparedDeployArtifact, ReleaseState,
        ReleaseStateStatus,
    };
    use homeboy_core::component::{Component, ScopedExtensionConfig};
    use homeboy_core::project::Project;
    use homeboy_core::test_support::with_isolated_home;
    use homeboy_extension_contract::manifest_capabilities::DeployCapability;
    use homeboy_extension_contract::{ExtensionManifest, RemotePathRootRule};
    use std::collections::HashMap;

    fn component() -> Component {
        Component::new(
            "fixture".to_string(),
            "/tmp/fixture".to_string(),
            "wp-content/plugins/fixture".to_string(),
            None,
        )
    }

    fn component_with_extension() -> Component {
        let mut component = component();
        component.extensions = Some(HashMap::from([(
            "wordpress".to_string(),
            ScopedExtensionConfig::default(),
        )]));
        component
    }

    fn install_wordpress_extension() {
        homeboy_core::config::save(&ExtensionManifest {
            id: "wordpress".to_string(),
            name: "WordPress".to_string(),
            version: "1.0.0".to_string(),
            deploy: Some(DeployCapability {
                verifications: Vec::new(),
                overrides: Vec::new(),
                protected_path_suffixes: Vec::new(),
                owner_hints: Vec::new(),
                archive_install: Vec::new(),
                remote_path_inference: Vec::new(),
                dependency_inference: Vec::new(),
                path_roots: vec![RemotePathRootRule {
                    path_prefix: "wp-content".to_string(),
                    root: "wp_content".to_string(),
                    strip_prefix: true,
                    detect_command: None,
                }],
                version_patterns: Vec::new(),
                since_tag: None,
            }),
            ..serde_json::from_value(serde_json::json!({
                "name": "WordPress",
                "version": "1.0.0"
            }))
            .expect("manifest")
        })
        .expect("save extension");
    }

    fn deploy_result() -> ComponentDeployResult {
        ComponentDeployResult::new(&component(), "/var/www/example")
    }

    /// A run where every component was only unavailable (no misconfiguration)
    /// compared nothing and must not exit 0; one compared component keeps it green.
    #[test]
    fn exit_code_fails_when_every_component_is_skipped() {
        let run = |results: Vec<ComponentDeployResult>| super::DeployOrchestrationResult {
            summary: super::DeploySummary {
                total: results.len() as u32,
                succeeded: 0,
                failed: 0,
                skipped: 0,
            },
            results,
            deploy_run_id: None,
        };
        let unavailable =
            || deploy_result().skipped(super::SkipReason::Unavailable, "rate limited");

        assert_eq!(run(vec![unavailable(), unavailable()]).exit_code(), 1);
        assert_eq!(
            run(vec![unavailable(), deploy_result().with_status("checked")]).exit_code(),
            0
        );
        assert_eq!(run(vec![]).exit_code(), 0);
    }

    fn release_state() -> ReleaseState {
        ReleaseState {
            commits_since_version: 1,
            code_commits: 1,
            docs_only_commits: 0,
            has_uncommitted_changes: false,
            baseline_ref: Some("v1.0.0".to_string()),
            baseline_warning: None,
        }
    }

    #[test]
    fn check_all_no_pull_head_config_matches_status_check_contract() {
        let config = DeployConfig::check_all_no_pull_head();

        assert!(config.component_ids.is_empty());
        assert!(config.all);
        assert!(!config.outdated);
        assert!(!config.behind_upstream);
        assert!(!config.dry_run);
        assert!(config.check);
        assert!(!config.force);
        assert!(config.skip_build);
        assert!(!config.keep_deps);
        assert_eq!(config.expected_version, None);
        assert!(config.no_pull);
        assert!(config.head);
        assert!(!config.tagged);
    }

    #[test]
    fn test_failed() {
        let result = ComponentDeployResult::failed(
            &component(),
            "/var/www/example",
            Some("1.0.0".to_string()),
            Some("0.9.0".to_string()),
            "deploy failed".to_string(),
        );

        assert_eq!(result.status, "failed");
        assert_eq!(result.local_version.as_deref(), Some("1.0.0"));
        assert_eq!(result.remote_version.as_deref(), Some("0.9.0"));
        assert_eq!(result.error.as_deref(), Some("deploy failed"));
    }

    #[test]
    fn test_applied_unverified() {
        let result = ComponentDeployResult::applied_unverified(
            &component(),
            "/var/www/example",
            Some("1.0.0".to_string()),
            Some("0.9.0".to_string()),
            "post-deploy verification unavailable".to_string(),
        );

        assert_eq!(result.status, "applied_unverified");
        assert_eq!(result.local_version.as_deref(), Some("1.0.0"));
        assert_eq!(result.remote_version.as_deref(), Some("0.9.0"));
        assert_eq!(
            result.error.as_deref(),
            Some("post-deploy verification unavailable")
        );
    }

    #[test]
    fn deployed_version_comparison_distinguishes_direction_and_unknown_versions() {
        let cases = [
            (Some("1.0.1"), Some("1.0.0"), ComponentStatus::NeedsUpdate),
            (Some("1.0.0"), Some("1.0.1"), ComponentStatus::BehindRemote),
            (Some("1.0.0"), Some("1.0.0"), ComponentStatus::UpToDate),
            (
                Some("1.0.0"),
                Some("1.0.0-rc.1"),
                ComponentStatus::NeedsUpdate,
            ),
            (
                Some("1.0.0-rc.1"),
                Some("1.0.0"),
                ComponentStatus::BehindRemote,
            ),
            (
                Some("not-a-version"),
                Some("1.0.0"),
                ComponentStatus::Unknown,
            ),
            (Some("1.0.0"), None, ComponentStatus::Unknown),
            (None, Some("1.0.0"), ComponentStatus::Unknown),
        ];

        for (local, remote, expected) in cases {
            assert_eq!(compare_deployed_versions(local, remote), expected);
        }
    }

    #[test]
    fn only_a_newer_configured_source_requires_deploy() {
        assert!(ComponentStatus::NeedsUpdate.requires_deploy());

        for status in [
            ComponentStatus::UpToDate,
            ComponentStatus::BehindRemote,
            ComponentStatus::BehindUpstream,
            ComponentStatus::SourceStale,
            ComponentStatus::RemoteModified,
            ComponentStatus::MixedDrift,
            ComponentStatus::Unknown,
        ] {
            assert!(!status.requires_deploy());
        }
        assert!(ComponentStatus::Missing.requires_deploy());
    }

    #[test]
    fn new_for_project_reports_effective_remote_path() {
        with_isolated_home(|_| {
            install_wordpress_extension();
            let project = Project {
                id: "site".to_string(),
                path_roots: HashMap::from([(
                    "wp_content".to_string(),
                    "/htdocs/wp-content".to_string(),
                )]),
                ..Project::default()
            };

            let result = ComponentDeployResult::new_for_project(
                &component_with_extension(),
                &project,
                "/srv/site",
            );

            assert_eq!(
                result.remote_path.as_deref(),
                Some("/htdocs/wp-content/plugins/fixture")
            );
        });
    }

    #[test]
    fn exact_ref_identity_is_persisted_in_serialized_deploy_evidence() {
        let result = deploy_result().with_exact_ref_identity(
            "origin/reviewed",
            "0123456789abcdef0123456789abcdef01234567",
            "/repos/component",
            "local",
        );
        let evidence = serde_json::to_value(result).expect("serialize deploy evidence");

        assert_eq!(evidence["requested_ref"], "origin/reviewed");
        assert_eq!(
            evidence["resolved_sha"],
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(evidence["source"], "/repos/component");
        assert_eq!(evidence["resolution_mode"], "local");
        assert_eq!(evidence["deployed_ref"], "origin/reviewed");
        assert_eq!(
            evidence["git_head"],
            "0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[test]
    fn deployment_provenance_evidence_is_persisted_in_serialized_deploy_result() {
        let result = deploy_result().with_deployment_provenance(DeploymentProvenanceEvidence {
            policy: "accepted-ref".to_string(),
            kind: "forge".to_string(),
            resolved_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            requested_ref: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            forge: Some("github".to_string()),
            reference: Some("https://github.com/acme/example/pull/42".to_string()),
        });

        let evidence = serde_json::to_value(result).expect("serialize deploy result");
        assert_eq!(evidence["deployment_provenance"]["policy"], "accepted-ref");
        assert_eq!(evidence["deployment_provenance"]["kind"], "forge");
        assert_eq!(
            evidence["deployment_provenance"]["reference"],
            "https://github.com/acme/example/pull/42"
        );
    }

    #[test]
    fn test_with_source_identity_preserves_local_path_for_non_git_component() {
        let component = component();
        let result = deploy_result().with_source_identity(&component, true);

        assert_eq!(result.local_path.as_deref(), Some("/tmp/fixture"));
        assert!(result.git_head.is_none());
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn test_with_source_identity_warns_for_head_deploy_from_linked_worktree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let linked = temp.path().join("linked");
        std::fs::create_dir(&repo).expect("repo dir");
        std::fs::write(repo.join("README.md"), "fixture\n").expect("fixture file");

        run_git(&repo, &["init"]);
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        run_git(&repo, &["worktree", "add", linked.to_str().unwrap()]);

        let mut component = component();
        component.local_path = linked.to_string_lossy().to_string();
        let result = deploy_result().with_source_identity(&component, true);

        assert_eq!(result.is_worktree, Some(true));
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("non-primary git worktree")));
    }

    #[test]
    fn test_with_source_identity_warns_for_detached_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).expect("repo dir");
        std::fs::write(repo.join("README.md"), "fixture\n").expect("fixture file");

        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["add", "README.md"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );
        run_git(&repo, &["checkout", "--detach", "HEAD"]);

        let mut component = component();
        component.local_path = repo.to_string_lossy().to_string();
        let result = deploy_result().with_source_identity(&component, false);

        assert!(result.git_branch.is_none());
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("configured_source_detached")));
    }

    #[test]
    fn prepared_artifact_rejects_changed_bytes_and_version_before_deploy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let artifact_path = temp.path().join("fixture.zip");
        std::fs::write(&artifact_path, "release bytes").expect("artifact");
        let artifact = PreparedDeployArtifact {
            component_id: "fixture".to_string(),
            path: artifact_path.display().to_string(),
            durable_path: artifact_path.display().to_string(),
            size_bytes: 13,
            sha256: super::sha256_file(&artifact_path).expect("sha"),
            version: "1.2.3".to_string(),
            tag: "v1.2.3".to_string(),
            source_commit: "0123456789abcdef".to_string(),
        };

        assert!(artifact.validate("fixture", Some("1.2.3")).is_ok());
        assert!(artifact.validate("fixture", Some("1.2.4")).is_err());
        let unbound = PreparedDeployArtifact {
            source_commit: String::new(),
            ..artifact.clone()
        };
        assert!(unbound.validate("fixture", Some("1.2.3")).is_err());
        assert!(artifact
            .validate_exact_source("fixture", Some("1.2.3"), "0123456789abcdef")
            .is_ok());
        assert!(artifact
            .validate_exact_source("fixture", Some("1.2.3"), "fedcba9876543210")
            .is_err());

        std::fs::write(&artifact_path, "changed bytes").expect("changed artifact");
        assert!(artifact.validate("fixture", Some("1.2.3")).is_err());
    }

    #[test]
    fn artifact_version_source_prefers_an_explicit_archive_path_over_a_repository_lockfile() {
        let component = Component {
            version_targets: Some(vec![
                homeboy_core::component::VersionTarget {
                    file: "npm-shrinkwrap.json".to_string(),
                    pattern: None,
                    artifact_path: None,
                },
                homeboy_core::component::VersionTarget {
                    file: "wp-codebox.php".to_string(),
                    pattern: None,
                    artifact_path: Some("wp-codebox/wp-codebox.php".to_string()),
                },
            ]),
            ..Component::default()
        };

        let source = artifact_version_source(&component).expect("archive version source");
        assert_eq!(source.file, "wp-codebox/wp-codebox.php");
        assert_eq!(source.path, "wp-codebox/wp-codebox.php");
    }

    #[test]
    fn prepared_artifact_identity_is_identical_in_each_target_result() {
        let artifact = PreparedDeployArtifact {
            component_id: "fixture".to_string(),
            path: "/source/fixture.zip".to_string(),
            durable_path: "/durable/fixture.zip".to_string(),
            size_bytes: 12,
            sha256: "abc123".to_string(),
            version: "1.2.3".to_string(),
            tag: "v1.2.3".to_string(),
            source_commit: "0123456789abcdef".to_string(),
        };
        let first = deploy_result().with_prepared_artifact(artifact.clone());
        let second = deploy_result().with_prepared_artifact(artifact);

        assert_eq!(first.prepared_artifact, second.prepared_artifact);
        assert_eq!(
            serde_json::to_value(&first).expect("first evidence")["prepared_artifact"]["sha256"],
            serde_json::to_value(&second).expect("second evidence")["prepared_artifact"]["sha256"],
        );
    }

    use homeboy_test_support::git::run as run_git;

    #[test]
    fn release_state_status_uses_needs_release_public_name() {
        let state = release_state();

        assert_eq!(state.status(), ReleaseStateStatus::NeedsRelease);
        assert_eq!(state.status().as_str(), "needs_release");
        assert_eq!(
            serde_json::to_value(state.status()).expect("serialize status"),
            serde_json::json!("needs_release")
        );
    }
}

/// Result of deploying to a single project within a multi-project run.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectDeployResult {
    pub project_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub results: Vec<ComponentDeployResult>,
    pub(crate) summary: DeploySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phase_timings: Option<PhaseTimingReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observation_run_id: Option<String>,
}

/// Result of a multi-project deployment.
#[derive(Debug, Clone, Serialize)]
pub struct MultiDeployResult {
    pub component_ids: Vec<String>,
    pub projects: Vec<ProjectDeployResult>,
    pub summary: MultiDeploySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy_run_id: Option<String>,
    /// Durable file checkpoint used by `--resume`; distinct from the activity run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_run_id: Option<String>,
}

/// Summary of multi-project deployment.
#[derive(Debug, Clone, Serialize)]
pub struct MultiDeploySummary {
    pub total_projects: u32,
    pub succeeded: u32,
    pub failed: u32,
    pub skipped: u32,
    pub planned: u32,
}

/// Summary of deploy orchestration.
#[derive(Debug, Clone, Default, Serialize)]

pub struct DeploySummary {
    pub(crate) total: u32,
    pub(crate) succeeded: u32,
    pub failed: u32,
    pub(crate) skipped: u32,
}

/// Result of deploy orchestration for multiple components.
#[derive(Debug, Clone, Serialize)]

pub struct DeployOrchestrationResult {
    pub results: Vec<ComponentDeployResult>,
    pub summary: DeploySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy_run_id: Option<String>,
}

impl DeployOrchestrationResult {
    /// The most useful diagnostic for a run whose exit code indicates failure.
    pub(crate) fn failure_detail(&self) -> Option<String> {
        self.results
            .iter()
            .find_map(|row| row.error.clone())
            .or_else(|| {
                [SkipReason::Misconfigured, SkipReason::Unavailable]
                    .into_iter()
                    .find_map(|reason| {
                        self.results.iter().find_map(|row| {
                            if row.skip_reason != Some(reason) {
                                return None;
                            }
                            row.skip_detail
                                .as_ref()
                                .map(|detail| format!("{}: {detail}", row.id))
                        })
                    })
            })
    }

    /// The run's process exit code. Non-zero when any component failed, any
    /// component was skipped as misconfigured, or only unavailable components
    /// remain after ignoring non-deployable attachments. Components that did
    /// deploy are unaffected; this only decides how the run is reported.
    pub fn exit_code(&self) -> i32 {
        let misconfigured = self
            .results
            .iter()
            .any(|row| row.skip_reason == Some(SkipReason::Misconfigured));
        let nothing_compared = self
            .results
            .iter()
            .any(|row| row.skip_reason == Some(SkipReason::Unavailable))
            && self.results.iter().all(|row| row.skip_reason.is_some());
        i32::from(self.summary.failed > 0 || misconfigured || nothing_compared)
    }
}
