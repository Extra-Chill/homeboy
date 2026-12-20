use clap::Args;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use sha2::{Digest, Sha256};

use homeboy::agents::agent_task_gate::{
    AgentTaskGateEnvironmentMode, AgentTaskGateEnvironmentPolicy, AgentTaskGateExecutionPolicy,
    AgentTaskGateExtensionInput, AgentTaskGateInputSource, AgentTaskGatePackageArtifactRequirement,
    AgentTaskGateRevealPolicy, AgentTaskGateToolchainRequirement, AgentTaskGateVisibility,
    VerifyGateOptions,
};
use homeboy::agents::agent_task_prerequisites::CookPrerequisite;
use homeboy::agents::agent_task_scheduler::AgentTaskCandidateCompletionPolicy;

fn parse_cook_prerequisite(value: &str) -> Result<CookPrerequisite, String> {
    CookPrerequisite::parse(value)
}

use super::super::super::super::agent_task_dispatch::DispatchArgs;
use super::super::super::review;

/// Options inherited by every child of a Cook batch.
#[derive(Args, Debug, Clone, PartialEq)]
pub struct CookOptionValues {
    /// Executor backend to request. Defaults to the configured coding backend.
    #[arg(long, value_name = "BACKEND")]
    pub backend: Option<String>,
    /// Provider ID when multiple providers serve the backend.
    #[arg(long, value_name = "PROVIDER_ID")]
    pub selector: Option<String>,
    /// Model override passed through to the provider.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Confirm a model override that pins the run instead of configured rotation.
    #[arg(long = "acknowledge-model-override", requires = "model")]
    pub acknowledge_model_override: bool,
    /// Secret environment variable name to hydrate for the provider. Repeatable.
    #[arg(long = "secret-env", value_name = "ENV")]
    pub secret_env: Vec<String>,
    /// Provider config JSON object, @file, or - for stdin.
    #[arg(long = "provider-config", value_name = "JSON")]
    pub provider_config: Option<String>,
    /// Read-only workspace evidence supplied to the provider. Repeatable.
    #[arg(long = "provider-evidence", value_name = "JSON", help = PROVIDER_EVIDENCE_DECLARATION, value_parser = parse_provider_evidence_input)]
    pub provider_evidence_inputs: Vec<AgentTaskProviderEvidenceInput>,
    /// Share a regular file with gates and the provider: JSON with id, source
    /// (absolute file path), and env (gate environment variable name). Repeatable.
    #[arg(long = "gate-file", value_name = "JSON", value_parser = parse_gate_file)]
    pub gate_files: Vec<AgentTaskGateFile>,
    /// Maximum Cook attempts before giving up. Each attempt re-runs the agent
    /// and gates; a later attempt can recover from a transient failure. This
    /// derives provider execution and same-provider remediation budgets. An
    /// explicit --model pins the provider route; use
    /// --acknowledge-model-override to confirm pinning it (default 3).
    #[arg(long = "max-attempts", default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    pub max_attempts: u32,

    /// Publish a non-empty candidate as a draft PR when every attempt fails a deterministic gate.
    #[arg(long)]
    pub publish_incomplete_draft: bool,
    /// Start the Cook only after this prerequisite: a pull request URL
    /// (satisfied when merged), an issue URL (satisfied when closed as
    /// completed), or a Homeboy run or Cook id (satisfied when it succeeds).
    /// The Cook is admitted now and waits, reported by `agent-task status`;
    /// once every prerequisite is satisfied it resolves its base and starts.
    /// A prerequisite that fails terminally (PR closed unmerged, issue closed
    /// as not planned, run failed) stops the Cook as blocked. Repeatable.
    #[arg(long = "after", value_name = "REF", value_parser = parse_cook_prerequisite)]
    pub after: Vec<CookPrerequisite>,
    /// Stop a Cook as blocked when its --after prerequisites are not all
    /// satisfied within SECONDS. Without it the Cook waits until they are
    /// satisfied or one fails.
    #[arg(long = "after-timeout", value_name = "SECONDS")]
    pub after_timeout_seconds: Option<u64>,
    #[command(flatten)]
    pub gates: VerifyGateArgs,
    #[command(flatten)]
    pub repro: ReproGateArgs,
    #[command(flatten)]
    pub self_review: SelfReviewArgs,
}

/// Opt-in self-review (#19588): an installed `review ai` reviewer extension
/// reviews the green candidate before publication.
#[derive(Args, Debug, Clone, PartialEq, Default)]
pub struct SelfReviewArgs {
    /// Review each green candidate with this installed `review ai` extension
    /// before publishing. The reviewer receives the task text and the
    /// repository's root `AGENTS.md`. A `block` verdict feeds its findings to
    /// the next attempt; with no attempt left the PR publishes as a draft
    /// carrying them. A skipped, failed or timed-out review is recorded and
    /// never blocks.
    #[arg(long = "self-review", value_name = "EXTENSION")]
    pub self_review: Option<String>,
}

impl SelfReviewArgs {
    /// Declare the reviewer on a Cook gate policy, persisted with its recipe.
    pub(crate) fn apply_to(&self, gates: &mut VerifyGateOptions) {
        if let Some(extension) = &self.self_review {
            gates.self_review = Some(
                homeboy::agents::agent_task_self_review::AgentTaskSelfReviewPolicy::new(
                    extension.clone(),
                ),
            );
        }
    }
}

/// Repro gates (#17653): commands that must fail on the Cook's base before
/// the provider starts and pass on the candidate. Without one, green gates do
/// not prove the issue is fixed.
#[derive(Args, Debug, Clone, PartialEq, Default)]
pub struct ReproGateArgs {
    /// Command that reproduces the issue: it must fail on the Cook's base and
    /// pass once the issue is fixed. Before the provider starts, Cook runs it
    /// against the base checkout in the same placement as the gates and records
    /// the result. If it passes on base, the Cook stops with
    /// `repro_passes_on_base` before dispatch. Otherwise it also runs as a
    /// visible gate on the candidate, and the review evidence records
    /// `repro: verified` or `repro: failed_on_candidate`. Without a repro the
    /// review evidence records `repro: none`. Repeatable.
    #[arg(long = "repro", value_name = "COMMAND")]
    pub repro: Vec<String>,
    /// Read one repro shell program from a file, like `--verify-file`. Homeboy
    /// snapshots the exact file bytes before submission.
    #[arg(long = "repro-file", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub repro_file: Vec<String>,
    /// Source paths keyed by their index in the snapshotted repro list.
    #[arg(skip)]
    pub(crate) snapshotted_repro_files: BTreeMap<usize, String>,
}

impl ReproGateArgs {
    pub(crate) fn is_declared(&self) -> bool {
        !self.repro.is_empty() || !self.repro_file.is_empty()
    }

    /// Resolve `--repro-file` inputs at the controller invocation directory.
    pub(crate) fn snapshot_file_inputs(&mut self) -> homeboy::core::Result<()> {
        for path in std::mem::take(&mut self.repro_file) {
            let (program, _) = snapshot_gate_file(
                "--repro-file",
                &path,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )?;
            self.snapshotted_repro_files.insert(self.repro.len(), path);
            self.repro.push(program);
        }
        Ok(())
    }

    /// Every repro program, reading unsnapshotted `--repro-file` inputs without
    /// recording them.
    pub(crate) fn programs(&self) -> homeboy::core::Result<Vec<(&'static str, String)>> {
        gate_programs(
            "--repro",
            "--repro-file",
            &self.repro,
            &self.repro_file,
            |index| self.snapshotted_repro_files.contains_key(&index),
        )
    }

    /// Declare the repro on a Cook gate policy. The Cook also runs each repro
    /// as a visible candidate gate.
    pub(crate) fn apply_to(&self, gates: &mut VerifyGateOptions) {
        gates.repro = self.repro.clone();
    }
}

/// Retains the operator's raw, explicitly supplied options alongside typed values.
/// Forwarding never reconstructs JSON declarations or compares CLI defaults.
#[derive(Debug, Clone)]
pub struct CookOptions {
    pub values: CookOptionValues,
    explicit: serde_json::Map<String, serde_json::Value>,
}

impl Default for CookOptions {
    fn default() -> Self {
        #[derive(clap::Parser)]
        struct Defaults {
            #[command(flatten)]
            cook: CookOptions,
        }
        <Defaults as clap::Parser>::parse_from(["cook"]).cook
    }
}

impl clap::Args for CookOptions {
    fn augment_args(command: clap::Command) -> clap::Command {
        CookOptionValues::augment_args(command)
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        CookOptionValues::augment_args_for_update(command)
    }
}

impl clap::FromArgMatches for CookOptions {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let command = CookOptionValues::augment_args(clap::Command::new("cook-options"));
        let explicit = command
            .get_arguments()
            .filter_map(|arg| {
                let id = arg.get_id().as_str();
                if matches.value_source(id) != Some(clap::parser::ValueSource::CommandLine) {
                    return None;
                }
                let long = arg.get_long()?;
                let raw = matches
                    .get_raw(id)?
                    .map(|value| serde_json::Value::String(value.to_string_lossy().into_owned()))
                    .collect::<Vec<_>>();
                let value = match arg.get_action() {
                    clap::ArgAction::SetTrue | clap::ArgAction::SetFalse => {
                        serde_json::Value::Bool(matches.get_flag(id))
                    }
                    clap::ArgAction::Append => serde_json::Value::Array(raw),
                    _ if raw.len() > 1 => serde_json::Value::Array(raw),
                    _ => raw.into_iter().next()?,
                };
                Some((long.to_string(), value))
            })
            .collect();
        let mut values = CookOptionValues::from_arg_matches(matches)?;
        for input in values.gate_files.clone() {
            values
                .gates
                .gate_environment
                .push((input.env, input.source.clone()));
            values
                .provider_evidence_inputs
                .push(AgentTaskProviderEvidenceInput {
                    id: input.id,
                    source: input.source,
                    include: Vec::new(),
                    exclude: Vec::new(),
                });
        }
        Ok(Self { values, explicit })
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl std::ops::Deref for CookOptions {
    type Target = CookOptionValues;
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl std::ops::DerefMut for CookOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.values
    }
}

impl CookOptions {
    pub(crate) fn child_flags(
        &self,
    ) -> homeboy::core::Result<serde_json::Map<String, serde_json::Value>> {
        let mut flags = self.explicit.clone();
        if !self.gates.gate_extension_inputs.is_empty() {
            let values = self
                .gates
                .gate_extension_inputs
                .iter()
                .map(|input| serde_json::to_string(input).map(serde_json::Value::String))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))?;
            flags.insert(
                "gate-extension-input".into(),
                serde_json::Value::Array(values),
            );
        }
        if flags.contains_key("gate-input") {
            let mut policy = AgentTaskGateEnvironmentPolicy {
                data_inputs: self.gates.gate_inputs.clone(),
                variables: self.gates.gate_environment.iter().cloned().collect(),
                preserve: self
                    .gates
                    .gate_environment_preserve
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            };
            let root = homeboy::agents::agent_task_gate::data_inputs::store_root()?;
            homeboy::agents::agent_task_gate::data_inputs::admit(&mut policy, &root)?;
            let values = policy
                .data_inputs
                .iter()
                .map(|input| serde_json::to_string(input).map(serde_json::Value::String))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| homeboy::core::Error::internal_json(e.to_string(), None))?;
            flags.insert("gate-input".into(), serde_json::Value::Array(values));
        }
        // File-backed gate programs are interpreted at the operator's invocation
        // directory, not at a later workflow worker's working directory.
        let command = CookOptionValues::augment_args(clap::Command::new("cook-options"));
        for arg in command.get_arguments() {
            if arg.get_value_hint() == clap::ValueHint::FilePath {
                let Some(value) = arg.get_long().and_then(|long| flags.get_mut(long)) else {
                    continue;
                };
                let cwd = std::env::current_dir().map_err(|error| {
                    homeboy::core::Error::internal_io(
                        error.to_string(),
                        Some("resolve the working directory".into()),
                    )
                })?;
                let paths = match value {
                    serde_json::Value::Array(paths) => paths.as_mut_slice(),
                    value => std::slice::from_mut(value),
                };
                for path in paths {
                    *path = serde_json::Value::String(
                        cwd.join(path.as_str().expect("path")).display().to_string(),
                    );
                }
            }
        }
        Ok(flags)
    }
}

/// A bounded, controller-projected input available to the provider as read-only
/// workspace evidence.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AgentTaskProviderEvidenceInput {
    pub id: String,
    pub source: String,
    /// Relative globs. Empty selects the default directory policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Relative globs removed after include selection. Exclude wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskGateFile {
    pub id: String,
    pub source: String,
    pub env: String,
}

fn parse_gate_file(value: &str) -> Result<AgentTaskGateFile, String> {
    let input: AgentTaskGateFile = serde_json::from_str(value)
        .map_err(|error| format!("invalid gate file declaration: {error}"))?;
    if input.id.trim().is_empty()
        || input.id.contains(['/', '\\'])
        || input.id == "."
        || input.id == ".."
    {
        return Err("gate file id must be a non-empty path-free name".into());
    }
    if input.env.is_empty()
        || !input.env.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
        })
    {
        return Err("gate file env must be an environment variable name".into());
    }
    if !Path::new(&input.source).is_absolute() || !Path::new(&input.source).is_file() {
        return Err("gate file source must be an existing absolute regular file".into());
    }
    Ok(input)
}

pub(crate) const PROVIDER_EVIDENCE_DECLARATION: &str = "JSON object with required `id` (unique, non-empty path-free name) and `source` (unique absolute regular file or directory): `--provider-evidence '{\"id\":\"evidence\",\"source\":\"/absolute/path\"}'`. Optional `include` and `exclude` are relative globs for directories. Each file or directory projection is capped by `agent_task.max_caller_data_bytes` (default 1 GiB), as with `--gate-input`. A directory is one immutable projection that preserves relative paths and a tree digest; media files over 1 MiB are omitted unless included.";

#[derive(Args, Debug, Clone, PartialEq)]
pub struct VerifyGateArgs {
    /// The global option, when Cook is reconstructed from durable argv.
    #[arg(skip)]
    pub(crate) skip_deps_hydration: bool,
    /// Deterministic verification command that must pass before the cook
    /// promotes its work (e.g. `--verify "cargo fmt --check"`).
    /// Gates run from the repository root: use repo-relative or `./` paths, or
    /// environment references for local paths. Submit validates gates synchronously.
    ///
    /// Repeat `--verify` to require multiple gates before promotion. Cook can
    /// infer a test gate when omitted. Gate output is included in review evidence.
    #[arg(long = "verify", value_name = "COMMAND")]
    pub verify: Vec<String>,
    /// Defer full verification to the PR's required CI checks. Cheap --verify
    /// gates still run before publication. Recover re-polls CI.
    #[arg(long)]
    pub verify_ci: bool,
    /// Read a public gate from a file relative to the invocation directory;
    /// the gate itself runs like `--verify`.
    ///
    /// Prefer this for loops, quotes, multiline programs, or `$variables`.
    /// Homeboy snapshots the exact file bytes before submission. Example:
    /// `--verify-file quality-gate.sh` containing
    /// `for file in src/*.rs; do cargo fmt --check -- "$file"; done`. The
    /// program runs under non-login POSIX `sh -c` (dash on Debian/Ubuntu) and a shebang
    /// is ignored, so bash-only syntax such as `set -o pipefail` fails as an
    /// invalid gate declaration; call `bash` explicitly when you need it.
    ///
    /// Every gate checkout carries `origin/<base>` at the Cook's base commit
    /// (a reworked PR's own base), so `git diff origin/<base>...HEAD` and
    /// `--changed-since origin/<base>` resolve on local and Lab runs alike.
    /// `__HOMEBOY_COOK_BASE_SHA__` in a gate names the same commit.
    #[arg(long = "verify-file", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub verify_file: Vec<String>,
    /// Like --verify, but the candidate must pass even if the base fails.
    #[arg(long, value_name = "COMMAND")]
    pub verify_require_pass: Vec<String>,
    /// Snapshot a must-pass gate from a file, like --verify-file.
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub verify_require_pass_file: Vec<String>,
    /// Name a public gate for reviewers (e.g. `--verify-label "lint=npm run
    /// lint"`). GATE matches a public verify command exactly or its file
    /// path. Unlabelled gates use their file name, else their command when it
    /// is one line, else `gate-N`. Repeatable.
    #[arg(long = "verify-label", value_name = "LABEL=GATE", value_parser = parse_verify_label)]
    pub verify_label: Vec<(String, String)>,
    /// Like `--verify`, but the command's output is treated as private: only a
    /// pass/fail summary is revealed by default (see `--private-gate-reveal`).
    /// Satisfies the same mandatory-gate requirement as `--verify`. Use for
    /// gates whose logs may contain secrets. Repeatable.
    #[arg(long = "private-verify", value_name = "COMMAND")]
    pub private_verify: Vec<String>,
    /// Read one private verification shell program from a file. The controller
    /// snapshots its bytes before submission; durable provenance records its
    /// digest and redaction policy, not its file path. Relative paths use the
    /// controller's invocation directory.
    #[arg(long = "private-verify-file", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub private_verify_file: Vec<String>,
    /// Attach `homeboy workload compare --kind bench` as a visible gate. The file is a bench
    /// compare spec (JSON: component, path, corpus, runner, fail_on,
    /// timeout_seconds). The gate compares the Cook's immutable base with the
    /// candidate checkout and passes or fails by the spec's `fail_on`
    /// regression policy (`new-blockers`, `regressions`, or `never`). The
    /// comparison runs both sides itself, so a red bench gate is never treated
    /// as an inherited baseline failure. Its artifact and aggregate summary
    /// appear in the gate result, the Cook summary, and the notification.
    /// Relative paths use the controller's invocation directory. Repeatable.
    #[arg(long = "verify-bench", value_name = "SPEC", value_hint = clap::ValueHint::FilePath)]
    pub verify_bench: Vec<String>,
    /// Declare the CPUs a gate reserves in local and Lab admission, overriding
    /// its measured demand (e.g. `--verify-weight "16=cargo test --workspace"`).
    /// COMMAND matches a `--verify`/`--private-verify` command exactly.
    /// Unmeasured, undeclared gates reserve `HOMEBOY_LAB_GATE_CPU_WEIGHT`
    /// (default 8). Repeatable.
    #[arg(long = "verify-weight", value_name = "CPUS=COMMAND", value_parser = parse_verify_weight)]
    pub verify_weight: Vec<(usize, String)>,
    /// Durable source metadata emitted by Homeboy-generated promotion commands.
    /// It carries the immutable provenance of an already snapshotted gate;
    /// private entries retain no source path.
    #[arg(long = "gate-input-source", value_name = "JSON", value_parser = parse_gate_input_source)]
    pub input_sources: Vec<AgentTaskGateInputSource>,
    /// How much of a `--private-verify` gate's output to reveal: `summary-only`
    /// (default) shows just pass/fail; other policies expose more detail.
    #[arg(
        long = "private-gate-reveal",
        default_value = "summary-only",
        value_name = "POLICY"
    )]
    pub private_gate_reveal: AgentTaskGateRevealPolicy,
    /// Gate scheduling policy: `ordered-fail-fast` (default) skips downstream
    /// gates after the first failure; `continue-all` runs every declared gate.
    #[arg(
        long = "gate-execution-policy",
        default_value = "ordered-fail-fast",
        value_name = "POLICY"
    )]
    #[arg(value_parser = ["ordered-fail-fast", "continue-all"])]
    pub gate_execution_policy: String,
    /// Default baseline policy for ordinary gates. `strict` stops on a red
    /// base, `new-failures-only` admits complete named test failures for
    /// comparison, and `require-pass` requires every candidate gate to pass.
    /// Use --verify-require-pass to exempt an individual gate from base admission.
    #[arg(long, default_value = "new-failures-only", value_parser = ["strict", "new-failures-only", "require-pass"])]
    pub baseline_policy: String,
    /// Wall-clock timeout, in seconds, for each verification gate command
    /// (default 1800 = 30 min). A gate exceeding this fails. `None` when not
    /// passed, so `recover --regate` can tell an explicit value from the default.
    #[arg(long = "gate-timeout-seconds", value_name = "SECONDS")]
    pub gate_timeout_seconds: Option<u64>,

    #[arg(skip)]
    pub(crate) component_gate_timeout_seconds: Option<u64>,
    /// How often, in seconds, to emit a heartbeat while a gate runs so long
    /// gates are not mistaken for a stalled cook (default 5).
    #[arg(
        long = "gate-heartbeat-interval-seconds",
        default_value_t = 5,
        value_name = "SECONDS"
    )]
    pub gate_heartbeat_interval_seconds: u64,
    /// Maximum time, in seconds, a gate may go without a liveness signal
    /// (default 300 = 5 min; 0 disables it, leaving only the gate timeout).
    /// Any output, or CPU/I/O work by the gate's process tree, counts until the
    /// gate emits its first `HOMEBOY_PROGRESS` marker; after that, only markers
    /// count. `None` when not passed.
    #[arg(
        long = "gate-no-progress-timeout-seconds",
        visible_alias = "gate-no-progress-seconds",
        value_name = "SECONDS"
    )]
    pub gate_no_progress_timeout_seconds: Option<u64>,
    /// Re-run gates that already recorded a passing result on a previous
    /// attempt instead of reusing the recorded pass. Off by default.
    #[arg(long = "rerun-completed-gates")]
    pub rerun_completed_gates: bool,

    /// Do not add the component's declared lint gate. By default, when the
    /// Cook resolves to a registered component whose configuration declares
    /// lint support (`scripts.lint` or a linked lint extension), Cook requires
    /// `homeboy review lint <component> --path <repository-relative-component>`
    /// before promotion so a
    /// candidate that fails the component's own CI lint cannot open a PR.
    #[arg(long = "no-component-lint-gate")]
    pub no_component_lint_gate: bool,
    /// Do not add the changed-component test gate. By default, in a checkout
    /// with several registered components, Cook runs
    /// `homeboy review test <component> --path <repository-relative-component>`
    /// for each component that declares test support and changed since the
    /// Cook base, unless a caller gate already runs that component's
    /// `review test`. In a single-component checkout with no caller gate, Cook
    /// infers the same test gate from a linked test extension or from changed
    /// packages that match an extension's `test_package_markers`.
    #[arg(long = "no-component-test-gate")]
    pub no_component_test_gate: bool,
    /// Environment for gate commands: `inherit` (default) extends the current
    /// environment; `replace` starts from an empty environment plus `--gate-env`.
    #[arg(
        long = "gate-environment-mode",
        default_value = "inherit",
        value_name = "MODE"
    )]
    #[arg(value_parser = ["inherit", "replace"])]
    pub gate_environment_mode: String,
    /// Execute deterministic gates on this admitted Lab runner before selecting private HOME.
    #[arg(long = "gate-runner", value_name = "RUNNER")]
    pub gate_runner: Option<String>,
    /// Required host inputs as JSON: host_tools names resolve through installed
    /// extension gate_host_tools mappings; secrets name required host variables.
    /// Missing inputs refuse admission without recording secret values.
    #[arg(long = "gate-requirements", value_name = "JSON", value_parser = parse_gate_requirements)]
    pub gate_requirements: Option<homeboy::agents::agent_task_gate::AgentTaskGateRequirements>,
    /// Extra environment variable for gate commands, as `NAME=VALUE`. Repeatable.
    #[arg(long = "gate-env", value_name = "NAME=VALUE", value_parser = parse_gate_environment)]
    pub gate_environment: Vec<(String, String)>,
    /// Preserve a required toolchain setting from the host as `NAME=SOURCE` or
    /// `NAME=SOURCE/relative/path`. The mapping is retained in gate evidence.
    #[arg(long = "gate-env-from", value_name = "NAME=SOURCE[/PATH]", value_parser = parse_gate_environment)]
    pub gate_environment_preserve: Vec<(String, String)>,
    /// Required executable to initialize before provider execution. Its probe is
    /// `COMMAND --version` in the final isolated gate environment. Repeatable.
    #[arg(long = "gate-toolchain", value_name = "COMMAND")]
    pub gate_toolchains: Vec<String>,
    /// Exact toolchain probe contract as JSON. Use when a probe needs arguments
    /// other than the `--version` default retained by `--gate-toolchain`.
    #[arg(long = "gate-toolchain-spec", value_name = "JSON", value_parser = parse_gate_toolchain_requirement)]
    pub gate_toolchain_specs: Vec<AgentTaskGateToolchainRequirement>,
    /// Caller-declared package resource readiness as a JSON object. The object
    /// defines its environment mapping, required paths or digests, and opaque
    /// remediation metadata. Repeat for multiple resources.
    #[arg(long = "gate-package-artifact", value_name = "JSON", value_parser = parse_gate_package_artifact)]
    pub gate_package_artifacts: Vec<AgentTaskGatePackageArtifactRequirement>,
    /// Explicit extension input as a JSON object with `id` and absolute
    /// `source`. Only selected inputs are copied into isolated HOME.
    #[arg(long = "gate-extension-input", value_name = "JSON", value_parser = parse_gate_extension_input)]
    pub gate_extension_inputs: Vec<AgentTaskGateExtensionInput>,

    /// Snapshot caller-local data for every gate, on local or Lab placement. Repeat for multiple files or directories (each capped by `agent_task.max_caller_data_bytes`, default 1 GiB); gates read the immutable snapshot through the declared env variable. Example: --gate-input '{"id":"capture","source":"/abs/site","env":"IMPORT_CAPTURE"}'. Preview validates and reports digest, size and env; recovery replays the recorded digest.
    #[arg(long = "gate-input", value_name = "JSON", value_parser = parse_gate_data_input)]
    pub gate_inputs: Vec<homeboy::agents::agent_task_gate::data_inputs::GateInput>,
    /// Run gates with an isolated `$HOME` so gate side effects do not touch the
    /// operator's home directory (default true).
    #[arg(
        long = "isolate-gate-home",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub isolate_gate_home: bool,
    /// Run gates with isolated XDG base directories so gate side effects do not
    /// touch the operator's config/cache/data dirs (default true).
    #[arg(
        long = "isolate-gate-xdg",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub isolate_gate_xdg: bool,
    /// Override the component's declared shared Cargo target policy for
    /// deterministic gates. Omit to inherit the repository component policy.
    #[arg(long = "gate-shared-cargo-target", action = clap::ArgAction::SetTrue, conflicts_with = "no_gate_shared_cargo_target")]
    pub gate_shared_cargo_target: bool,
    /// Explicitly keep deterministic gate Cargo output local to its workspace.
    #[arg(long = "no-gate-shared-cargo-target", action = clap::ArgAction::SetTrue)]
    pub no_gate_shared_cargo_target: bool,
}
impl Default for VerifyGateArgs {
    /// The gate contract with no declared gates and every CLI default applied.
    fn default() -> Self {
        #[derive(clap::Parser)]
        struct Defaults {
            #[command(flatten)]
            gates: VerifyGateArgs,
        }
        <Defaults as clap::Parser>::parse_from(["homeboy"]).gates
    }
}

impl VerifyGateArgs {
    pub(crate) fn hydrates_dependencies(&self) -> bool {
        !self.skip_deps_hydration && !crate::commands::skip_deps_hydration()
    }

    /// The per-gate wall-clock timeout this contract runs with.
    pub(crate) fn effective_gate_timeout_seconds(&self) -> u64 {
        self.gate_timeout_seconds
            .or(self.component_gate_timeout_seconds)
            .unwrap_or_else(|| VerifyGateOptions::default().gate_timeout_seconds)
            .max(1)
    }

    /// The per-gate no-progress window this contract runs with; `0` disables it.
    pub(crate) fn effective_gate_no_progress_timeout_seconds(&self) -> u64 {
        self.gate_no_progress_timeout_seconds
            .unwrap_or_else(|| VerifyGateOptions::default().gate_no_progress_timeout_seconds)
    }

    pub(crate) fn has_deterministic_gate(&self) -> bool {
        !self.verify.is_empty()
            || !self.verify_file.is_empty()
            || !self.verify_require_pass.is_empty()
            || !self.verify_require_pass_file.is_empty()
            || !self.private_verify.is_empty()
            || !self.private_verify_file.is_empty()
            || !self.verify_bench.is_empty()
    }

    /// Every visible `--verify` program, reading unsnapshotted `--verify-file`
    /// inputs without recording them, so a pre-handoff check judges the same
    /// programs the Cook later runs (#20235).
    pub(crate) fn visible_programs(&self) -> homeboy::core::Result<Vec<(&'static str, String)>> {
        let mut programs = gate_programs(
            "--verify",
            "--verify-file",
            &self.verify,
            &self.verify_file,
            |index| {
                self.input_sources
                    .iter()
                    .filter(|source| source.visibility == AgentTaskGateVisibility::Visible)
                    .nth(index)
                    .is_some_and(|source| source.source_kind == "file")
            },
        )?;
        programs.extend(gate_programs(
            "--verify-require-pass",
            "--verify-require-pass-file",
            &self.verify_require_pass,
            &self.verify_require_pass_file,
            |_| false,
        )?);
        Ok(programs)
    }

    /// Whether this gate contract carries retained provenance from a
    /// Homeboy-generated replay. Such a contract was already resolved by the
    /// original controller, including component-declared gates or their
    /// explicit opt-out, so it must not be widened again. Call before
    /// [`Self::snapshot_file_inputs`], which records provenance for new inputs.
    pub(crate) fn has_retained_contract(&self) -> bool {
        !self.input_sources.is_empty()
    }

    /// Append a controller-derived public gate with inline provenance, unless
    /// the identical program is already declared. `label` is the reviewer
    /// name for a generated program too long to show (#20799).
    pub(crate) fn push_controller_verify(
        &mut self,
        program: String,
        source_kind: &str,
        label: Option<String>,
        cook_base_diff_only: bool,
    ) {
        if self.verify.contains(&program) || self.private_verify.contains(&program) {
            return;
        }
        let mut source = inline_gate_source(
            &program,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        );
        source.source_kind = source_kind.to_string();
        source.label = label;
        source.cook_base_diff_only = cook_base_diff_only;
        self.input_sources.push(source);
        self.verify.push(program);
    }

    /// Declare a controller-derived public gate ahead of every other gate, so
    /// a cheap check produces evidence before long suites run (#19718).
    pub(crate) fn prepend_changed_component_lint(
        &mut self,
        program: String,
        label: Option<String>,
    ) {
        if self.verify.contains(&program) || self.private_verify.contains(&program) {
            return;
        }
        let mut source = inline_gate_source(
            &program,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
        );
        source.source_kind = "homeboy-injected".to_string();
        source.label = label;
        source.cook_base_diff_only = true;
        self.input_sources.insert(0, source);
        self.verify.insert(0, program);
    }

    /// Resolve file inputs while the controller invocation directory still owns
    /// relative-path semantics, before Cook can provision or dispatch anything.
    pub(crate) fn snapshot_file_inputs(&mut self) -> homeboy::core::Result<()> {
        if !self.gate_inputs.is_empty() {
            let mut policy = AgentTaskGateEnvironmentPolicy {
                data_inputs: self.gate_inputs.clone(),
                variables: self.gate_environment.iter().cloned().collect(),
                preserve: self.gate_environment_preserve.iter().cloned().collect(),
                ..Default::default()
            };
            let root = homeboy::agents::agent_task_gate::data_inputs::store_root()?;
            homeboy::agents::agent_task_gate::data_inputs::admit(&mut policy, &root)?;
            self.gate_inputs = policy.data_inputs;
        }
        if !self.input_sources.is_empty() {
            if !self.verify_file.is_empty()
                || !self.private_verify_file.is_empty()
                || !self.verify_bench.is_empty()
                || !self.verify_require_pass.is_empty()
                || !self.verify_require_pass_file.is_empty()
                || !self.verify_label.is_empty()
            {
                return Err(homeboy::core::Error::validation_invalid_argument(
                    "gate-input-source",
                    "cannot combine retained gate provenance with file inputs or labels",
                    None,
                    Some(vec!["Use inline --verify or --private-verify commands with --gate-input-source, or let Homeboy snapshot the file inputs.".to_string()]),
                ));
            }
            return Ok(());
        }
        let labels = std::mem::take(&mut self.verify_label);
        let label_for = |matches: &dyn Fn(&str) -> bool| {
            labels
                .iter()
                .find(|(_, gate)| matches(gate))
                .map(|(label, _)| label.clone())
        };
        if let Some((_, gate)) = labels.iter().find(|(_, gate)| {
            !self.verify.contains(gate)
                && !self.verify_require_pass.contains(gate)
                && !self
                    .verify_file
                    .iter()
                    .chain(&self.verify_require_pass_file)
                    .any(|path| verify_file_matches(path, gate))
        }) {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "verify-label",
                format!("`{gate}` matches no public verify command or file path"),
                Some(gate.clone()),
                Some(vec![
                    "Use LABEL=GATE where GATE is a declared public verify command or file path."
                        .to_string(),
                ]),
            ));
        }
        self.input_sources.extend(self.verify.iter().map(|program| {
            let mut source = inline_gate_source(
                program,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            );
            source.label = label_for(&|gate| gate == program);
            source
        }));
        for spec in std::mem::take(&mut self.verify_bench) {
            let program = bench_gate_program(&spec)?;
            if !self.verify.contains(&program) {
                let mut source = inline_gate_source(
                    &program,
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                );
                source.source_kind = "verify-bench".to_string();
                self.input_sources.push(source);
                self.verify.push(program);
            }
        }
        self.input_sources
            .extend(self.private_verify.iter().map(|program| {
                inline_gate_source(
                    program,
                    AgentTaskGateVisibility::Private,
                    self.private_gate_reveal,
                )
            }));
        let public_files = std::mem::take(&mut self.verify_file);
        for path in public_files {
            let (program, mut source) = snapshot_gate_file(
                "--verify-file",
                &path,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )?;
            source.label = label_for(&|gate| verify_file_matches(&path, gate));
            self.verify.push(program);
            self.input_sources.push(source);
        }
        for program in std::mem::take(&mut self.verify_require_pass) {
            let mut source = inline_gate_source(
                &program,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            );
            source.label = label_for(&|gate| gate == program);
            source.require_pass = true;
            self.verify.push(program);
            self.input_sources.push(source);
        }
        for path in std::mem::take(&mut self.verify_require_pass_file) {
            let (program, mut source) = snapshot_gate_file(
                "--verify-require-pass-file",
                &path,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )?;
            source.label = label_for(&|gate| verify_file_matches(&path, gate));
            source.require_pass = true;
            self.verify.push(program);
            self.input_sources.push(source);
        }
        let private_files = std::mem::take(&mut self.private_verify_file);
        for path in private_files {
            let (program, source) = snapshot_gate_file(
                "--private-verify-file",
                &path,
                AgentTaskGateVisibility::Private,
                self.private_gate_reveal,
            )?;
            self.private_verify.push(program);
            self.input_sources.push(source);
        }
        Ok(())
    }
}

/// Whether a `--verify-label` GATE names this `--verify-file` path. Cook
/// batches absolutize file paths for their children, so GATE matches the
/// path's trailing components.
fn verify_file_matches(path: &str, gate: &str) -> bool {
    path == gate || Path::new(path).ends_with(gate.trim_start_matches("./"))
}

/// Compile one `--verify-bench` spec file into its Cook bench gate program.
/// The spec is read now, while the controller invocation directory still owns
/// relative-path semantics; the gate itself carries every field inline.
fn bench_gate_program(path: &str) -> homeboy::core::Result<String> {
    let json = fs::read_to_string(path).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "--verify-bench",
            format!("cannot read bench compare spec `{path}`: {error}"),
            Some(path.to_string()),
            None,
        )
    })?;
    let spec = homeboy::core::extension::workload::corpus::BenchCompareSpec::parse(&json)?;
    homeboy::core::extension::workload::corpus::cook_gate_program(&spec)
}

fn inline_gate_source(
    program: &str,
    visibility: AgentTaskGateVisibility,
    redaction_policy: AgentTaskGateRevealPolicy,
) -> AgentTaskGateInputSource {
    AgentTaskGateInputSource {
        visibility,
        source_kind: "inline".to_string(),
        path: None,
        sha256: format!("sha256:{:x}", Sha256::digest(program.as_bytes())),
        size_bytes: program.len() as u64,
        redaction_policy,
        label: None,
        require_pass: false,
        cook_base_diff_only: false,
    }
}

const MAX_GATE_FILE_BYTES: u64 = 1024 * 1024;

fn gate_programs(
    inline_flag: &'static str,
    file_flag: &'static str,
    inline: &[String],
    files: &[String],
    from_file: impl Fn(usize) -> bool,
) -> homeboy::core::Result<Vec<(&'static str, String)>> {
    let mut programs: Vec<_> = inline
        .iter()
        .enumerate()
        .map(|(index, program)| {
            (
                if from_file(index) {
                    file_flag
                } else {
                    inline_flag
                },
                program.clone(),
            )
        })
        .collect();
    for path in files {
        programs.push((file_flag, read_cook_gate_file(file_flag, path)?));
    }
    Ok(programs)
}

pub(crate) fn read_cook_gate_file(flag: &str, input: &str) -> homeboy::core::Result<String> {
    read_gate_file(input).map_err(|mut error| {
        let problem = error.details["problem"].as_str().unwrap_or(&error.message);
        error.message =
            format!("{flag}: {problem} (rule: readable gate file)").replace(['\n', '\r'], " ");
        error.details["field"] = flag.into();
        error.details["problem"] = error.message.clone().into();
        error.details["rule"] = "readable gate file".into();
        error
    })
}

fn read_gate_file(input: &str) -> homeboy::core::Result<String> {
    let path = Path::new(input);
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("cannot read `{input}`: {error}"),
            Some(input.to_string()),
            Some(vec!["Pass a readable shell-program file relative to the controller invocation directory, or use an inline --verify command.".to_string()]),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` is not a regular file"),
            Some(input.to_string()),
            None,
        ));
    }
    if metadata.len() == 0 {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` is empty; provide one shell program"),
            Some(input.to_string()),
            None,
        ));
    }
    if metadata.len() > MAX_GATE_FILE_BYTES {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` exceeds the {MAX_GATE_FILE_BYTES}-byte limit"),
            Some(input.to_string()),
            None,
        ));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("cannot safely open `{input}`: {error}"),
            Some(input.to_string()),
            None,
        )
    })?;
    let opened = file.metadata().map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("cannot inspect `{input}` after opening: {error}"),
            Some(input.to_string()),
            None,
        )
    })?;
    #[cfg(unix)]
    let same_identity = metadata.dev() == opened.dev() && metadata.ino() == opened.ino();
    #[cfg(not(unix))]
    // Platforms without a portable device/inode API still validate the same
    // opened descriptor as a bounded regular file. Unix adds identity pinning.
    let same_identity = true;
    if !opened.is_file() || !same_identity || opened.len() > MAX_GATE_FILE_BYTES {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` changed to an unsafe file while opening"),
            Some(input.to_string()),
            None,
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_GATE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "verification gate file",
                format!("cannot read `{input}`: {error}"),
                Some(input.to_string()),
                None,
            )
        })?;
    if bytes.len() as u64 > MAX_GATE_FILE_BYTES {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` exceeds the {MAX_GATE_FILE_BYTES}-byte limit"),
            Some(input.to_string()),
            None,
        ));
    }
    String::from_utf8(bytes).map_err(|error| {
        homeboy::core::Error::validation_invalid_argument(
            "verification gate file",
            format!("`{input}` is not valid UTF-8 shell text: {error}"),
            Some(input.to_string()),
            None,
        )
    })
}

fn snapshot_gate_file(
    flag: &str,
    input: &str,
    visibility: AgentTaskGateVisibility,
    redaction_policy: AgentTaskGateRevealPolicy,
) -> homeboy::core::Result<(String, AgentTaskGateInputSource)> {
    let program = read_cook_gate_file(flag, input)?;
    let sha256 = format!("sha256:{:x}", Sha256::digest(program.as_bytes()));
    let size_bytes = program.len() as u64;
    Ok((
        program,
        AgentTaskGateInputSource {
            visibility,
            source_kind: "file".to_string(),
            path: (visibility == AgentTaskGateVisibility::Visible).then(|| input.to_string()),
            sha256,
            size_bytes,
            redaction_policy,
            label: None,
            require_pass: false,
            cook_base_diff_only: false,
        },
    ))
}
impl From<VerifyGateArgs> for VerifyGateOptions {
    fn from(args: VerifyGateArgs) -> Self {
        let hydrate_dependencies = args.hydrates_dependencies();
        let gate_timeout_seconds = args.effective_gate_timeout_seconds();
        let gate_no_progress_timeout_seconds = args.effective_gate_no_progress_timeout_seconds();
        let named_extensions = homeboy::agents::agent_task_gate::gate_test_extension_ids(
            args.verify
                .iter()
                .chain(&args.private_verify)
                .map(String::as_str),
        );
        Self {
            verify: args.verify,
            verify_ci: args.verify_ci,
            private_verify: args.private_verify,
            // `--repro` is Cook-only; see `ReproGateArgs::apply_to`.
            repro: Vec::new(),
            test_execution_plan: None,
            input_sources: args.input_sources,
            private_gate_reveal: args.private_gate_reveal,
            execution_policy: match args.gate_execution_policy.as_str() {
                "continue-all" => AgentTaskGateExecutionPolicy::ContinueAll,
                _ => AgentTaskGateExecutionPolicy::OrderedFailFast,
            },
            baseline_policy: match args.baseline_policy.as_str() {
                "strict" => homeboy::agents::agent_task_gate::BaselinePolicy::Strict,
                "require-pass" => homeboy::agents::agent_task_gate::BaselinePolicy::RequirePass,
                _ => homeboy::agents::agent_task_gate::BaselinePolicy::NewFailuresOnly,
            },
            gate_timeout_seconds,
            gate_heartbeat_interval_seconds: args.gate_heartbeat_interval_seconds,
            gate_no_progress_timeout_seconds,
            rerun_completed_gates: args.rerun_completed_gates,

            gate_environment: AgentTaskGateEnvironmentPolicy {
                timeout_source: if args.gate_timeout_seconds.is_some() {
                    Some(homeboy::agents::agent_task_gate::GateTimeoutSource::Flag)
                } else {
                    args.component_gate_timeout_seconds
                        .map(|_| homeboy::agents::agent_task_gate::GateTimeoutSource::Component)
                },
                lab_runner: args.gate_runner,
                auto_offload: false,
                lab_priority: None,
                requirements: args.gate_requirements.unwrap_or_default(),
                mode: match args.gate_environment_mode.as_str() {
                    "replace" => AgentTaskGateEnvironmentMode::Replace,
                    _ => AgentTaskGateEnvironmentMode::Inherit,
                },
                variables: args
                    .gate_environment
                    .into_iter()
                    .collect::<BTreeMap<_, _>>(),
                preserve: args
                    .gate_environment_preserve
                    .into_iter()
                    .collect::<BTreeMap<_, _>>(),
                isolate_home: args.isolate_gate_home,
                isolate_xdg: args.isolate_gate_xdg,
                hydrate_rust_cache: true,
                hydrate_dependencies,
                shared_cargo_target: args
                    .gate_shared_cargo_target
                    .then_some(true)
                    .or_else(|| args.no_gate_shared_cargo_target.then_some(false)),
                admitted_component_id: None,
                component_cwd: None,
                extension_inputs: args.gate_extension_inputs,
                extension_sources: Vec::new(),
                named_extensions,
                data_inputs: args.gate_inputs,
                cpu_weights: args
                    .verify_weight
                    .into_iter()
                    .map(|(cpus, command)| (command, cpus))
                    .collect(),
                // Bound once the candidate's base is known (#16888).
                base_ref: None,
            },
            gate_toolchains: args
                .gate_toolchains
                .into_iter()
                .map(|command| AgentTaskGateToolchainRequirement {
                    resolve_only: false,
                    command,
                    probe_arguments: vec!["--version".to_string()],
                })
                .chain(args.gate_toolchain_specs)
                .collect(),
            gate_package_artifacts: args.gate_package_artifacts,
            gate_diagnostic_sidecars: Vec::new(),
            hydrate_dependencies,
            // `--self-review` is Cook-only; see `SelfReviewArgs::apply_to`.
            self_review: None,
            // Linked worktrees exist only after Cook provisions them.
            linked_components: None,
        }
    }
}

fn parse_gate_package_artifact(
    value: &str,
) -> Result<AgentTaskGatePackageArtifactRequirement, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("invalid gate package artifact declaration: {error}"))
}

fn parse_gate_input_source(value: &str) -> Result<AgentTaskGateInputSource, String> {
    let source: AgentTaskGateInputSource = serde_json::from_str(value)
        .map_err(|error| format!("invalid gate input source declaration: {error}"))?;
    if source.visibility == AgentTaskGateVisibility::Private && source.path.is_some() {
        return Err("private gate input source must not include a path".to_string());
    }
    Ok(source)
}

fn parse_gate_toolchain_requirement(
    value: &str,
) -> Result<AgentTaskGateToolchainRequirement, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("invalid gate toolchain requirement: {error}"))
}

fn parse_gate_data_input(
    value: &str,
) -> Result<homeboy::agents::agent_task_gate::data_inputs::GateInput, String> {
    serde_json::from_str(value).map_err(|error| format!("invalid gate input: {error}"))
}

fn parse_gate_extension_input(value: &str) -> Result<AgentTaskGateExtensionInput, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("invalid gate extension input declaration: {error}"))
}

fn parse_gate_requirements(
    value: &str,
) -> Result<homeboy::agents::agent_task_gate::AgentTaskGateRequirements, String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

fn parse_verify_weight(value: &str) -> Result<(usize, String), String> {
    let (cpus, command) = value
        .split_once('=')
        .ok_or_else(|| "expected CPUS=COMMAND".to_string())?;
    let cpus = cpus
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|cpus| *cpus > 0)
        .ok_or_else(|| format!("`{cpus}` is not a positive CPU count"))?;
    if command.trim().is_empty() {
        return Err("gate command must not be empty".to_string());
    }
    Ok((cpus, command.to_string()))
}

fn parse_verify_label(value: &str) -> Result<(String, String), String> {
    let (label, gate) = value
        .split_once('=')
        .ok_or_else(|| "expected LABEL=GATE".to_string())?;
    let label = label.trim();
    if label.is_empty() || label.contains('\n') {
        return Err("gate label must be one non-empty line".to_string());
    }
    if gate.trim().is_empty() {
        return Err("gate must not be empty".to_string());
    }
    Ok((label.to_string(), gate.to_string()))
}

fn parse_gate_environment(value: &str) -> Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .ok_or_else(|| "expected NAME=VALUE".to_string())?;
    if name.is_empty() || name.contains('=') {
        return Err("environment variable name must not be empty or contain '='".to_string());
    }
    Ok((name.to_string(), value.to_string()))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        gates: VerifyGateArgs,
    }

    #[test]
    fn gate_input_preview_rejects_collisions() {
        let _lock = homeboy::core::test_support::env_lock();
        let source = tempfile::NamedTempFile::new().unwrap();
        let declaration = |id: &str, env: &str| {
            serde_json::json!({"id":id,"env":env,"source":source.path()}).to_string()
        };
        for (first, second, extra) in [
            (
                declaration("same", "FIRST"),
                declaration("same", "SECOND"),
                false,
            ),
            (
                declaration("first", "SAME"),
                declaration("second", "SAME"),
                false,
            ),
            (
                declaration("first", "COLLISION"),
                declaration("second", "SECOND"),
                true,
            ),
        ] {
            let mut argv = vec![
                "cook".to_string(),
                "--gate-input".into(),
                first,
                "--gate-input".into(),
                second,
            ];
            if extra {
                argv.extend(["--gate-env".into(), "COLLISION=value".into()]);
            }
            let mut args = TestCli::try_parse_from(argv).unwrap();
            assert!(args.gates.snapshot_file_inputs().is_err());
        }
    }

    #[test]
    fn gate_file_supplies_gate_environment_and_provider_evidence() {
        #[derive(Parser)]
        struct OptionsCli {
            #[command(flatten)]
            cook: CookOptions,
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let source = file.path().display().to_string();
        let declaration =
            serde_json::json!({"id":"accept-gate", "env":"ACCEPT_GATE", "source":source})
                .to_string();
        let args = OptionsCli::try_parse_from(["cook", "--gate-file", &declaration]).unwrap();
        assert_eq!(
            args.cook.gates.gate_environment,
            vec![("ACCEPT_GATE".into(), source.clone())]
        );
        assert_eq!(args.cook.provider_evidence_inputs[0].source, source);
        assert_eq!(args.cook.provider_evidence_inputs[0].id, "accept-gate");
        let flags = args.cook.child_flags().unwrap();
        assert_eq!(flags["gate-file"], serde_json::json!([declaration]));
    }

    #[test]
    fn gate_file_rejects_invalid_declarations_before_dispatch() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let valid = serde_json::json!({
            "id": "accept-gate", "env": "ACCEPT_GATE", "source": file.path()
        });
        for (field, value) in [
            ("id", ""),
            ("id", "../gate"),
            ("env", "1_GATE"),
            ("env", "BAD=NAME"),
            ("source", "relative.sh"),
            ("source", directory.path().to_str().unwrap()),
        ] {
            let mut declaration = valid.clone();
            declaration[field] = value.into();
            assert!(
                parse_gate_file(&declaration.to_string()).is_err(),
                "{declaration}"
            );
        }
        let mut unknown = valid;
        unknown["unexpected"] = true.into();
        assert!(parse_gate_file(&unknown.to_string()).is_err());
    }

    #[test]
    fn forwarding_keeps_explicit_defaults_and_raw_repeatable_values() {
        #[derive(Parser)]
        struct OptionsCli {
            #[command(flatten)]
            cook: CookOptions,
        }

        let defaults = OptionsCli::try_parse_from(["cook"]).unwrap();
        assert!(defaults.cook.child_flags().unwrap().is_empty());

        let config = r#"{ "nested": { "enabled": true } }"#;
        let explicit = OptionsCli::try_parse_from([
            "cook",
            "--max-attempts",
            "3",
            "--isolate-gate-home",
            "true",
            "--isolate-gate-xdg",
            "false",
            "--provider-config",
            config,
            "--gate-env",
            "FIRST=with=equals",
            "--gate-env",
            "SECOND=two words",
        ])
        .unwrap();
        assert_eq!(
            explicit.cook.child_flags().unwrap(),
            serde_json::json!({
                "max-attempts": "3",
                "isolate-gate-home": "true",
                "isolate-gate-xdg": "false",
                "provider-config": config,
                "gate-env": ["FIRST=with=equals", "SECOND=two words"],
            })
            .as_object()
            .unwrap()
            .clone(),
        );
    }

    #[test]
    fn shared_file_inputs_use_clap_metadata_to_resolve_operator_paths() {
        #[derive(Parser)]
        struct OptionsCli {
            #[command(flatten)]
            cook: CookOptions,
        }
        let command = CookOptionValues::augment_args(clap::Command::new("shared"));
        let cwd = std::env::current_dir().unwrap();
        for arg in command.get_arguments() {
            if arg.get_value_hint() != clap::ValueHint::FilePath {
                continue;
            }
            let long = arg.get_long().unwrap();
            for path in [
                "relative.sh".to_string(),
                cwd.join("absolute.sh").display().to_string(),
            ] {
                let options = OptionsCli::try_parse_from([
                    "cook".to_string(),
                    format!("--{long}"),
                    path.clone(),
                ])
                .unwrap();
                let flags = options.cook.child_flags().unwrap();
                let expected = serde_json::Value::String(cwd.join(&path).display().to_string());
                if matches!(arg.get_action(), clap::ArgAction::Append) {
                    assert_eq!(flags[long], serde_json::json!([expected]));
                } else {
                    assert_eq!(flags[long], expected);
                }
            }
        }
    }

    #[test]
    fn every_shared_option_round_trips_through_the_child_cook() {
        use crate::cli_surface::{Cli, Commands, Placement};
        use crate::commands::agent_task::args::{AgentTaskCommand, AgentTaskFanoutCommand};
        use crate::commands::agent_task::cook_batch::compile;
        use clap::Args;
        use serde_json::Value;
        fn parse(argv: &[&str]) -> super::super::AgentTaskFanoutCookBatchArgs {
            let mut full = vec!["homeboy", "agent-task", "fanout", "cook-batch"];
            full.extend_from_slice(argv);
            let cli = Cli::try_parse_from(full).unwrap();
            let Commands::AgentTask(task) = cli.command else {
                panic!("agent-task")
            };
            let AgentTaskCommand::Fanout(fanout) = task.command else {
                panic!("fanout")
            };
            let AgentTaskFanoutCommand::CookBatch(batch) = fanout.command;
            *batch
        }
        let gate_file = serde_json::json!({"id":"shared-gate", "env":"SHARED_GATE", "source":std::env::current_dir().unwrap().join("Cargo.toml")}).to_string();
        let gate_input = serde_json::json!({"id":"capture", "env":"CAPTURE", "source":std::env::current_dir().unwrap().join("Cargo.toml")}).to_string();
        let options = [
            ("gate-file", gate_file.as_str()),
            ("backend", "fixture"), ("selector", "provider"), ("model", "model"),
            ("secret-env", "TOKEN"),
            ("provider-config", r#"{ "exact": true }"#),
            ("provider-evidence", r#"{"id":"evidence","source":"/evidence"}"#),
            ("max-attempts", "7"),
            ("verify", "printf '%s' \"$VALUE\""), ("verify-file", "/public.sh"),
            ("verify-require-pass", "test -f accepted"), ("verify-require-pass-file", "/acceptance.sh"),
            ("private-verify", "private check"), ("private-verify-file", "/private.sh"),
            ("verify-bench", "/bench-spec.json"),
            ("repro", "test -f FIXED"), ("repro-file", "/repro.sh"),
            ("gate-input-source", r#"{"visibility":"visible","source_kind":"inline","sha256":"sha256:abc","size_bytes":1,"redaction_policy":"full_evidence"}"#),
            ("verify-weight", "2=printf '%s' \"$VALUE\""),
            ("verify-label", "value=printf '%s' \"$VALUE\""),
            ("private-gate-reveal", "full-evidence"),
            ("gate-execution-policy", "continue-all"), ("baseline-policy", "strict"),
            ("gate-timeout-seconds", "42"),
            ("gate-heartbeat-interval-seconds", "7"), ("gate-no-progress-timeout-seconds", "11"),
            ("gate-environment-mode", "replace"), ("gate-runner", "lab"),
            ("gate-requirements", r#"{"host_tools":["tool"],"secrets":["TOKEN"]}"#),
            ("gate-env", "NAME=with=equals"), ("gate-env-from", "CACHE=HOME/cache"),
            ("gate-toolchain", "rustc"),
            ("gate-toolchain-spec", r#"{"command":"custom","probe_arguments":["probe"]}"#),
            ("gate-package-artifact", r#"{"id":"pkg","environment":{"name":"PKG"},"remediation":{}}"#),
            ("gate-extension-input", r#"{"id":"extension","source":"/extension"}"#),
            ("gate-input", gate_input.as_str()),
            ("isolate-gate-home", "false"), ("isolate-gate-xdg", "false"),
            ("self-review", "fixture-reviewer"),
            ("after", "https://github.com/Extra-Chill/homeboy/pull/20586"),
            ("after-timeout", "3600"),
        ].into_iter().collect::<BTreeMap<_, _>>();
        let command = CookOptionValues::augment_args(clap::Command::new("shared"));
        // Gate inputs are admitted into the data root that HOME selects, once
        // at compile and again when checking the child. Hold the shared
        // environment lock so a concurrent test cannot swap HOME in between.
        crate::test_support::with_isolated_home(|_| {
            for cargo_target in ["gate-shared-cargo-target", "no-gate-shared-cargo-target"] {
                let mut argv = vec!["--repo".to_string(), "scratch".to_string()];
                for arg in command.get_arguments() {
                    let long = arg.get_long().unwrap();
                    if matches!(
                        long,
                        "gate-shared-cargo-target" | "no-gate-shared-cargo-target"
                    ) && long != cargo_target
                    {
                        continue;
                    }
                    argv.push(format!("--{long}"));
                    if arg.get_action().takes_values() {
                        argv.push(
                            options
                                .get(long)
                                .expect("fixture for every shared value")
                                .to_string(),
                        );
                        if matches!(long, "verify" | "private-verify" | "gate-toolchain") {
                            argv.extend([format!("--{long}"), options[long].to_string()]);
                        }
                    }
                }
                argv.push("https://github.com/Extra-Chill/homeboy/issues/16214".into());
                let args = parse(&argv.iter().map(String::as_str).collect::<Vec<_>>());
                let definition = compile(&args, Placement::Auto, None).unwrap();
                crate::commands::workflow::validate(&definition).unwrap();
                let child = definition.steps[2].cook.as_ref().unwrap();
                let mut argv = vec!["homeboy".to_string(), "agent-task".into(), "cook".into()];
                for (key, value) in child {
                    match value {
                        Value::Bool(true) => argv.push(format!("--{key}")),
                        Value::String(value) => argv.extend([format!("--{key}"), value.clone()]),
                        Value::Array(values) => {
                            for value in values {
                                argv.extend([
                                    format!("--{key}"),
                                    value.as_str().unwrap().to_string(),
                                ]);
                            }
                        }
                        _ => panic!("unexpected child value: {value}"),
                    }
                }
                let cli = Cli::try_parse_from(argv).unwrap();
                let Commands::AgentTask(task) = cli.command else {
                    panic!("agent-task")
                };
                let AgentTaskCommand::Cook(cook) = task.command else {
                    panic!("Cook")
                };
                let mut expected = args.cook.values.clone();
                let mut input_policy = AgentTaskGateEnvironmentPolicy {
                    data_inputs: expected.gates.gate_inputs.clone(),
                    ..Default::default()
                };
                homeboy::agents::agent_task_gate::data_inputs::admit(
                    &mut input_policy,
                    &homeboy::agents::agent_task_gate::data_inputs::store_root().unwrap(),
                )
                .unwrap();
                expected.gates.gate_inputs = input_policy.data_inputs;
                assert_eq!(cook.dispatch.cook.values, expected);
                assert_eq!(
                    cook.dispatch.cook.child_flags().unwrap(),
                    args.cook.child_flags().unwrap()
                );
            }
        });
    }

    #[test]
    fn declared_gate_requirements_refuse_missing_secret_at_public_preflight() {
        let options: VerifyGateOptions = TestCli::try_parse_from([
            "homeboy",
            "--verify",
            "true",
            "--gate-requirements",
            r#"{"secrets":["HOMEBOY_TEST_MISSING_GATE_SECRET_17592"]}"#,
        ])
        .unwrap()
        .gates
        .into();
        let root = tempfile::tempdir().unwrap();
        let error = options.preflight(root.path()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("HOMEBOY_TEST_MISSING_GATE_SECRET_17592"),
            "{error}"
        );
        let persisted = serde_json::to_string(&options).unwrap();
        assert!(persisted.contains("HOMEBOY_TEST_MISSING_GATE_SECRET_17592"));
    }

    #[test]
    fn gate_policy_cli_options_compile_to_typed_gate_policy() {
        let defaults: VerifyGateOptions = TestCli::try_parse_from(["homeboy"])
            .expect("parse default gate policy")
            .gates
            .into();
        assert!(defaults.gate_environment.isolate_home);
        assert!(defaults.gate_environment.isolate_xdg);

        // The short alias sets the same window; zero disables it.
        let options: VerifyGateOptions =
            TestCli::try_parse_from(["homeboy", "--gate-no-progress-seconds", "0"])
                .expect("parse disabled no-progress window")
                .gates
                .into();
        assert_eq!(options.gate_no_progress_timeout_seconds, 0);
        assert!(options.gate_no_progress_timeout().is_zero());

        let options: VerifyGateOptions = TestCli::try_parse_from([
            "homeboy",
            "--gate-environment-mode",
            "replace",
            "--gate-env",
            "FEATURE=enabled",
            "--gate-extension-input",
            r#"{"id":"wordpress","source":"/opt/extensions/wordpress","identity":"sha256:content"}"#,
        ])
        .expect("parse gate environment")
        .gates
        .into();
        assert_eq!(
            options.gate_environment.mode,
            AgentTaskGateEnvironmentMode::Replace
        );
        assert_eq!(options.gate_environment.variables["FEATURE"], "enabled");
        assert_eq!(
            options.gate_environment.extension_inputs,
            vec![AgentTaskGateExtensionInput {
                id: "wordpress".to_string(),
                source: "/opt/extensions/wordpress".to_string(),
                identity: Some("sha256:content".to_string()),
                sealed_manifest: None,
            }]
        );

        let options: VerifyGateOptions = TestCli::try_parse_from([
            "homeboy",
            "--isolate-gate-home",
            "false",
            "--isolate-gate-xdg",
            "false",
        ])
        .expect("parse gate isolation opt-outs")
        .gates
        .into();
        assert!(!options.gate_environment.isolate_home);
        assert!(!options.gate_environment.isolate_xdg);
    }

    /// #18869: `--verify-bench` compiles its spec into one visible bench gate
    /// bound to the Cook base and the candidate checkout.
    #[test]
    fn verify_bench_compiles_spec_into_a_visible_cook_bench_gate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let spec = temp.path().join("bench.json");
        fs::write(&spec, r#"{"corpus":"$CAPTURE","fail_on":"regressions"}"#).expect("write spec");
        let parsed = TestCli::try_parse_from(["homeboy", "--verify-bench", spec.to_str().unwrap()])
            .expect("parse --verify-bench");
        let mut gates = parsed.gates;
        assert!(gates.has_deterministic_gate());

        gates.snapshot_file_inputs().expect("compile bench gate");

        assert!(gates.verify_bench.is_empty());
        assert_eq!(
            gates.verify,
            vec!["homeboy workload compare --kind bench --cook-gate --base __HOMEBOY_COOK_BASE_SHA__ --head WORKTREE --path . --corpus '$CAPTURE' --fail-on regressions".to_string()]
        );
        assert_eq!(gates.input_sources.len(), 1);
        assert_eq!(gates.input_sources[0].source_kind, "verify-bench");

        fs::write(&spec, r#"{"corpus":"/c","base":"main"}"#).expect("pin base");
        let mut pinned =
            TestCli::try_parse_from(["homeboy", "--verify-bench", spec.to_str().unwrap()])
                .expect("parse")
                .gates;
        assert!(pinned.snapshot_file_inputs().is_err());
    }

    #[test]
    fn file_gate_snapshots_exact_bytes_and_private_provenance_is_redacted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let public = temp.path().join("public.sh");
        let private = temp.path().join("private.sh");
        let public_program = "for file in src/*.rs; do printf '%s\\n' \"$file\"; done\n";
        let private_program = "printf 'secret $TOKEN'\n";
        fs::write(&public, public_program).expect("write public gate");
        fs::write(&private, private_program).expect("write private gate");
        let mut gates = VerifyGateArgs {
            verify_file: vec![public.display().to_string()],
            private_verify_file: vec![private.display().to_string()],
            ..TestCli::try_parse_from(["homeboy"])
                .expect("parse defaults")
                .gates
        };

        gates.snapshot_file_inputs().expect("snapshot gate files");
        fs::write(&public, "exit 1\n").expect("mutate source after snapshot");

        assert_eq!(gates.verify, vec![public_program]);
        assert_eq!(gates.private_verify, vec![private_program]);
        assert_eq!(gates.input_sources.len(), 2);
        assert_eq!(gates.input_sources[0].source_kind, "file");
        assert_eq!(
            gates.input_sources[0].path.as_deref(),
            Some(public.to_str().unwrap())
        );
        assert!(gates.input_sources[0].sha256.starts_with("sha256:"));
        assert_eq!(gates.input_sources[1].path, None);
        assert_eq!(
            gates.input_sources[1].redaction_policy,
            AgentTaskGateRevealPolicy::SummaryOnly
        );
        let persisted = serde_json::to_value(VerifyGateOptions::from(gates))
            .expect("serialize durable gate policy");
        assert_eq!(persisted["input_sources"][0]["source_kind"], "file");
        assert_eq!(
            persisted["input_sources"][1]["path"],
            serde_json::Value::Null
        );
        assert_eq!(
            persisted["input_sources"][1]["redaction_policy"],
            "summary_only"
        );
        // Private gate command text follows the established trusted durable
        // recipe contract so retry/adoption can replay it; public projections
        // must redact it instead of claiming encrypted storage.
        assert_eq!(persisted["private_verify"][0], private_program);
    }

    #[test]
    fn file_gate_rejects_missing_empty_and_oversized_inputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let empty = temp.path().join("empty.sh");
        let oversized = temp.path().join("oversized.sh");
        fs::write(&empty, "").expect("write empty gate");
        fs::write(&oversized, vec![b'x'; MAX_GATE_FILE_BYTES as usize + 1])
            .expect("write oversized gate");
        for path in [temp.path().join("missing.sh"), empty, oversized] {
            let error = snapshot_gate_file(
                "--verify-file",
                path.to_str().unwrap(),
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )
            .expect_err("invalid gate file must fail");
            assert_eq!(
                error.code,
                homeboy::core::ErrorCode::ValidationInvalidArgument
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_gate_rejects_symlinks_and_fifos_without_reading_them() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source.sh");
        let symlink_path = temp.path().join("link.sh");
        let fifo_path = temp.path().join("gate.fifo");
        fs::write(&source, "exit 0\n").expect("write source");
        symlink(&source, &symlink_path).expect("create symlink");
        Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("run mkfifo");
        for path in [&symlink_path, &fifo_path] {
            snapshot_gate_file(
                "--verify-file",
                path.to_str().unwrap(),
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )
            .expect_err("unsafe file type must fail");
        }
    }

    #[test]
    fn gate_toolchain_spec_preserves_non_default_probe_arguments() {
        let options: VerifyGateOptions = TestCli::try_parse_from([
            "homeboy",
            "--gate-toolchain",
            "plain-tool",
            "--gate-toolchain-spec",
            r#"{"command":"custom-tool","probe_arguments":["probe","--json"]}"#,
        ])
        .expect("parse plain and structured toolchain declarations")
        .gates
        .into();

        assert_eq!(
            options.gate_toolchains,
            vec![
                AgentTaskGateToolchainRequirement {
                    resolve_only: false,
                    command: "plain-tool".to_string(),
                    probe_arguments: vec!["--version".to_string()],
                },
                AgentTaskGateToolchainRequirement {
                    resolve_only: false,
                    command: "custom-tool".to_string(),
                    probe_arguments: vec!["probe".to_string(), "--json".to_string()],
                },
            ]
        );
    }

    #[derive(Parser)]
    struct CookHelpCli {
        #[command(flatten)]
        cook: AgentTaskCookArgs,
    }

    fn rendered_cook_help() -> String {
        use clap::CommandFactory;
        CookHelpCli::command().render_long_help().to_string()
    }

    fn rendered_cook_batch_help() -> String {
        crate::cli_surface::Cli::command_with_scoped_lab_args()
            .find_subcommand("agent-task")
            .expect("agent-task command")
            .find_subcommand("fanout")
            .expect("fanout command")
            .find_subcommand("cook-batch")
            .expect("cook-batch command")
            .clone()
            .render_long_help()
            .to_string()
    }

    fn rendered_compact_cook_batch_help() -> String {
        crate::cli_surface::Cli::command_with_scoped_lab_args()
            .find_subcommand("agent-task")
            .expect("agent-task command")
            .find_subcommand("fanout")
            .expect("fanout command")
            .find_subcommand("cook-batch")
            .expect("cook-batch command")
            .clone()
            .render_help()
            .to_string()
    }

    #[test]
    fn provider_evidence_help_and_parse_diagnostic_share_the_declaration_contract() {
        let error = parse_provider_evidence_input("/absolute/path")
            .expect_err("bare provider evidence paths must be rejected");
        assert!(error.contains(PROVIDER_EVIDENCE_DECLARATION), "{error}");

        for help in [rendered_cook_help(), rendered_cook_batch_help()] {
            assert!(help.contains(PROVIDER_EVIDENCE_DECLARATION), "{help}");
        }
    }

    #[test]
    fn cook_batch_compact_help_keeps_advanced_controls_in_help_full() {
        let compact = rendered_compact_cook_batch_help();
        let full = rendered_cook_batch_help();

        for expected in [
            "--help-full",
            "--repo <REPO_SLUG_OR_PRIMARY_PATH>",
            "--verify <COMMAND>",
            "--max-concurrency <N>",
            "--join <all|any|N>",
            "--preview",
            "--run-plan",
            "--placement <PLACEMENT>",
            "Omit --repo to infer a registered component",
            "homeboy runs watch <instance>",
            "Two phases:",
            "Verification is required:",
            "--placement lab",
        ] {
            assert!(compact.contains(expected), "missing {expected}:\n{compact}");
        }

        for advanced in [
            "--provider-config <JSON>",
            "--gate-toolchain <COMMAND>",
            "--gate-environment-mode <MODE>",
            "--max-duration <SECONDS>",
        ] {
            assert!(
                !compact.contains(advanced),
                "compact help leaked {advanced}:\n{compact}"
            );
            assert!(
                full.contains(advanced),
                "full help omitted {advanced}:\n{full}"
            );
        }

        assert!(
            compact.len() <= 6_000,
            "compact cook-batch help is {} bytes",
            compact.len()
        );
        assert!(
            full.len() > compact.len() * 2,
            "full cook-batch help is not materially larger"
        );
    }

    #[test]
    fn cook_help_documents_core_workflow_flags() {
        let help = rendered_cook_help();
        // Each core flag renders with operator-facing help, not a blank line.
        assert!(help.contains("--goal"), "{help}");
        assert!(help.contains("Workspace handle the cook edits"), "{help}");
        assert!(
            help.contains("created after durable Cook admission through Homeboy's native"),
            "{help}"
        );
        assert!(
            help.contains("Deterministic verification command"),
            "{help}"
        );
        assert!(help.contains("--verify-file"), "{help}");
        assert!(help.contains("for file in src/*.rs"), "{help}");
        assert!(help.contains("before opening the pull request"), "{help}");
        assert!(
            help.contains("A cap that cannot fund configured rotation is rejected"),
            "{help}"
        );
        assert!(help.contains("--acknowledge-model-override"), "{help}");
        assert!(
            help.contains("Suppress intermediate Cook progress"),
            "{help}"
        );
    }

    #[test]
    fn cook_and_materialized_apply_help_distinguish_promotion_from_executor_selection() {
        use clap::CommandFactory;

        let help = rendered_cook_help();
        assert!(help.contains("Legacy promotion-provider argv"), "{help}");
        assert!(help.contains("no longer invokes this command"), "{help}");
        assert!(help.contains("--backend or --selector"), "{help}");
        assert!(help.contains("promotion-provider --help"), "{help}");
        assert!(!help.contains("--provider-command"), "{help}");

        let command = crate::cli_surface::Cli::command();
        let apply_help = command
            .find_subcommand("agent-task")
            .unwrap()
            .find_subcommand("promotion-provider")
            .unwrap()
            .clone()
            .render_long_help()
            .to_string();
        for term in [
            "homeboy/agent-task-promotion-apply-request/v1",
            "homeboy/agent-task-promotion-apply-response/v1",
            "workspace_path",
        ] {
            assert!(apply_help.contains(term), "{apply_help}");
        }
    }

    #[test]
    fn compact_cook_help_explains_backend_resolution() {
        use clap::CommandFactory;

        let command = crate::cli_surface::Cli::command();
        let help = command
            .find_subcommand("agent-task")
            .expect("agent-task command")
            .find_subcommand("cook")
            .expect("Cook command")
            .clone()
            .render_long_help()
            .to_string();
        assert!(
            help.contains("Backend selection: pass --backend explicitly"),
            "{help}"
        );
        assert!(
            help.contains("multiple ready routes require an explicit choice"),
            "{help}"
        );
    }

    #[test]
    fn declared_lab_budget_derives_from_provider_and_gate_timeouts() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "homeboy",
                "agent-task",
                "cook",
                "--no-finalize",
                "--prompt",
                "test",
                "--to-worktree",
                "repo@branch",
            ];
            argv.extend_from_slice(extra);
            let cli = crate::cli_surface::Cli::try_parse_from(argv).expect("parse Cook");
            let crate::cli_surface::Commands::AgentTask(agent_task) = cli.command else {
                panic!("agent-task command");
            };
            let super::super::AgentTaskCommand::Cook(cook) = agent_task.command else {
                panic!("Cook command");
            };
            cook.declared_lab_budget_seconds()
        };
        // Provider ceiling is 3x the base timeout; one gate when none declared.
        for (extra, expected) in [
            (vec![], 3 * 1_200 + 1_800),
            (vec!["--timeout-ms", "600000"], 3 * 600 + 1_800),
            (
                vec![
                    "--verify",
                    "a",
                    "--verify",
                    "b",
                    "--gate-timeout-seconds",
                    "60",
                ],
                3 * 1_200 + 2 * 60,
            ),
        ] {
            assert_eq!(parse(&extra), expected, "{extra:?}");
        }
    }

    #[test]
    fn cook_cli_preflight_explains_the_default_provider_budget_conflict() {
        let cli = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--max-attempts",
            "3",
            "--no-finalize",
            "--prompt",
            "test",
            "--to-worktree",
            "repo@branch",
        ])
        .expect("parse Cook with the default provider budget");
        let crate::cli_surface::Commands::AgentTask(agent_task) = cli.command else {
            panic!("agent-task command");
        };
        let super::super::AgentTaskCommand::Cook(cook) = agent_task.command else {
            panic!("Cook command");
        };
        // Resolve through the real budget resolver with no configured rotation:
        // that is the shape this error message exists for.
        let core: homeboy::agents::agent_task_dispatch_service::DispatchCoreInputs =
            cook.dispatch.core.clone().into();
        let budget =
            homeboy::agents::agent_task_dispatch_plan::resolve_execution_budget(&core, None, None)
                .expect("single-provider budget");
        assert_eq!(budget.max_provider_executions, 1);
        assert_eq!(budget.max_provider_rotations, 0);

        let error = homeboy::agents::agent_task_service::validate_effective_cook_budget(
            cook.max_attempts,
            &budget,
        )
        .expect_err("default provider budget must not silently discard Cook retries");
        assert!(
            error
                .message
                .contains("--max-provider-executions 3 --max-same-provider-retries 2"),
            "{}",
            error.message
        );
    }

    #[test]
    fn draft_pr_conflicts_with_no_finalize() {
        let draft = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "implement the issue",
            "--to-worktree",
            "homeboy@existing",
            "--draft-pr",
        ])
        .expect("draft Cook parses");
        let crate::cli_surface::Commands::AgentTask(agent_task) = draft.command else {
            panic!("agent-task command");
        };
        let super::super::AgentTaskCommand::Cook(draft) = agent_task.command else {
            panic!("Cook command");
        };
        assert!(draft.draft_pr);
        assert!(crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "implement the issue",
            "--to-worktree",
            "homeboy@existing",
            "--no-finalize",
            "--draft-pr",
        ])
        .is_err());
    }

    #[test]
    fn publish_ready_parses_and_conflicts_with_forced_draft() {
        let cook = |extra: &[&str]| {
            let mut argv = vec![
                "homeboy",
                "agent-task",
                "cook",
                "--prompt",
                "implement the issue",
                "--to-worktree",
                "homeboy@existing",
            ];
            argv.extend_from_slice(extra);
            crate::cli_surface::Cli::try_parse_from(argv)
        };
        let parsed = cook(&["--publish", "ready"]).expect("ready Cook parses");
        let crate::cli_surface::Commands::AgentTask(agent_task) = parsed.command else {
            panic!("agent-task command");
        };
        let super::super::AgentTaskCommand::Cook(parsed) = agent_task.command else {
            panic!("Cook command");
        };
        assert_eq!(
            parsed.publish,
            Some(homeboy::core::defaults::AgentTaskPublishMode::Ready)
        );
        assert!(cook(&["--publish", "ready", "--draft-pr"]).is_err());
        assert!(cook(&["--publish", "sometimes"]).is_err());
    }
}

#[derive(Args, Debug, Clone)]
#[command(disable_help_flag = true)]
pub struct AgentTaskCookArgs {
    /// Show compact task-first Cook help. Use `--help-full` for the complete
    /// Cook option reference.
    #[arg(short = 'h', long, action = clap::ArgAction::HelpShort)]
    pub help: Option<bool>,
    /// Show the complete Cook option reference.
    #[arg(long = "help-full", action = clap::ArgAction::HelpLong)]
    pub help_full: Option<bool>,
    #[command(flatten)]
    pub dispatch: DispatchArgs,
    /// Controller-resolved component selector retained across replay while
    /// --repo carries the canonical owning repository.
    #[arg(long = "component", value_name = "COMPONENT_ID", hide = true)]
    pub component: Option<String>,
    /// Completion rule for isolated candidates: wait for all results (default)
    /// or promote the first successful candidate.
    #[arg(long, default_value_t = AgentTaskCandidateCompletionPolicy::WaitAll, value_name = "POLICY")]
    pub candidate_completion: AgentTaskCandidateCompletionPolicy,
    /// The durable Cook identity a daemon `step` runs. Equivalent to `--run-id`
    /// and accepted only inside that step.
    #[arg(long = "cook-id", hide = true, conflicts_with = "run_id")]
    pub cook_id: Option<String>,
    /// The workflow instance whose Cook step this is. Set by the workflow
    /// runner; the step waits for a terminal Cook disposition.
    #[arg(long = "workflow-instance", hide = true)]
    pub workflow_instance: Option<String>,
    #[arg(long, hide = true)]
    pub attempt_run_id: Option<String>,
    #[arg(long, hide = true)]
    pub attempt_plan: Option<String>,
    /// Resolve the Cook plan without creating a run or worktree; no gate is
    /// required. Prints JSON with replay arguments; `--human` for a summary.
    #[arg(long)]
    pub preview: bool,
    /// With --preview, run the declared gates once on the resolved base in a
    /// throwaway checkout, before any provider work. A gate red on base fails
    /// the preview, naming the gate and its last error line.
    #[arg(long = "check-gates", requires = "preview")]
    pub check_gates: bool,
    /// With --preview, report each base-comparable gate's result on the resolved
    /// base without admitting a Cook. Exits nonzero if any gate does not pass.
    #[arg(long, requires = "preview", conflicts_with = "check_gates")]
    pub run_base_gates: bool,
    /// Print Cook ID and status command.
    #[arg(long, conflicts_with_all = ["preview", "cook_id"])]
    pub detach: bool,
    /// One-line statement of what a successful cook must achieve. Recorded as
    /// framing metadata for the provider task and used for review. Without
    /// --prompt, it supplies the one provider task.
    #[arg(long, value_name = "TEXT")]
    pub goal: Option<String>,
    /// Lab admission lane for this Cook's steps: `high` waiters take a freed
    /// slot before `normal` ones (FIFO within a lane). Use it for short
    /// follow-ups such as publish fixes. Defaults to `normal`, or to
    /// HOMEBOY_LAB_PRIORITY when set.
    #[arg(long, value_name = "LANE", value_parser = ["normal", "high"])]
    pub priority: Option<String>,
    /// Workspace handle the cook edits, verifies, and finalizes into. The handle
    /// is `<repo>@<branch-slug>`, where the slug replaces every character of
    /// --head outside [A-Za-z0-9_-] with `-`, so branch `fix/1234-x` is handle
    /// `repo@fix-1234-x`. Existing destinations are reused. A missing destination
    /// is created after durable Cook admission through Homeboy's native
    /// worktree lifecycle. When omitted, an explicit
    /// --cwd is the canonical destination. Otherwise, --repo plus --head (or
    /// --task-url) derives it; a handle disagreeing with --head is refused.
    /// An explicit --workspace or --cwd Git checkout
    /// can infer --repo when its remote maps to exactly one
    /// configured component; an explicit --repo must match that checkout. When
    /// paired with --cwd, this must name the same existing local or active
    /// registered linked task worktree; --cwd remains the Cook workspace
    /// authority.
    #[arg(long, value_name = "HANDLE")]
    pub to_worktree: Option<String>,
    /// Legacy promotion-provider argv. Omit it for native promotion.
    #[arg(
        long = "provider-argv",
        value_name = "ARG",
        long_help = "Legacy promotion-provider argv (repeatable, executable first). Cook now applies candidates natively and no longer invokes this command. Omit this flag for native promotion; use --backend or --selector to choose the coding executor. For the separate materialized apply protocol, see `homeboy agent-task promotion-provider --help`."
    )]
    pub provider_argv: Vec<String>,
    /// Stop after the work is verified but before opening the pull request,
    /// leaving the committed change on the worktree branch for manual review or
    /// a later `agent-task review`/finalize.
    #[arg(long = "no-finalize")]
    pub no_finalize: bool,
    /// Land the pull request after successful publication and green CI.
    #[arg(long, conflicts_with = "no_finalize")]
    pub ship: bool,
    /// Open a draft even with a verified repro (unverified Cook PRs are drafts).
    /// Existing pull requests keep their draft or ready state.
    #[arg(long = "draft-pr", conflicts_with = "no_finalize")]
    pub draft_pr: bool,
    /// How a green Cook leaves its PR: `draft` keeps an existing draft PR as a
    /// draft; `ready` marks it ready for review after the candidate head is
    /// pushed and observed as the PR head. Red, unproven, or partial Cooks stay
    /// drafts either way. Defaults to /agent_task/publish_mode, then `draft`.
    #[arg(
        long = "publish",
        value_name = "MODE",
        conflicts_with_all = ["no_finalize", "draft_pr"],
        value_parser = publish_mode_parser()
    )]
    pub publish: Option<homeboy::core::defaults::AgentTaskPublishMode>,
    /// Return the complete cook report, including nested promotion and gate evidence.
    #[arg(long)]
    pub full: bool,
    /// Suppress intermediate Cook progress lines after the durable run identity.
    /// The final result still contains status and evidence commands for orchestration.
    #[arg(long)]
    pub no_progress: bool,
    /// Base branch the finalized pull request targets and the branch changes are
    /// diffed against. When omitted, Cook resolves configured repository or
    /// remote default-branch evidence before retaining its deferred `main`
    /// compatibility default when the provider has not materialized a checkout.
    #[arg(long, value_name = "BRANCH")]
    pub base: Option<String>,
    /// Immutable authoritative base selected by Cook preview. Hidden because
    /// this is controller replay state, not a user-facing branch selector.
    #[arg(
        long = "prepared-base-sha",
        value_name = "SHA",
        hide = true,
        value_parser = parse_prepared_base_sha
    )]
    pub prepared_base_sha: Option<String>,
    /// Head branch to push and open the PR from. With an issue task URL, Cook
    /// reworks its single open linked PR, otherwise derives a fresh branch;
    /// several open linked PRs require an explicit PR URL. The chosen route is
    /// reported as cook_issue_resolution. With a PR task URL, omitting --head
    /// or passing the PR's head reworks the PR; any other head starts a fresh
    /// branch from the resolved base with the PR as context. This or
    /// --task-url is required when --to-worktree is omitted.
    #[arg(long, value_name = "BRANCH")]
    pub head: Option<String>,
    /// Title for the finalized pull request. Defaults to a title derived from
    /// the goal / commit.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,
    /// Commit message for the cook's committed change. Defaults to a message
    /// derived from the goal.
    #[arg(long, value_name = "TEXT")]
    pub commit_message: Option<String>,
    /// Branch names the cook refuses to push to or target directly, as a safety
    /// guard. Repeatable; defaults to the standard protected set.
    #[arg(long = "protected-branch", default_values_t = review::default_protected_branches(), value_name = "BRANCH")]
    pub protected_branches: Vec<String>,
    /// Idempotent admission key. While a Cook admitted with this key is in
    /// flight, another submission with it returns that Cook's ids and status
    /// instead of admitting a second Cook. The key is free once the Cook is
    /// terminal.
    #[arg(long, value_name = "KEY")]
    pub admission_key: Option<String>,
    /// Admit an intentional concurrent Cook for the same --task-url instead
    /// of following an identical launch. Without --head, an issue Cook gets
    /// its own derived slice head.
    #[arg(long = "allow-concurrent-task")]
    pub allow_concurrent_task: bool,
    /// Require a separate durable acceptance verdict before PR finalization.
    #[arg(long)]
    pub require_acceptance: bool,
    /// Authority allowed to issue the acceptance verdict.
    #[arg(long, requires = "require_acceptance")]
    pub acceptance_authority: Option<String>,
    /// Policy the acceptance authority applies.
    #[arg(long, requires = "require_acceptance")]
    pub acceptance_policy: Option<String>,
    /// Controller-resolved repository identity for a supplied checkout. This is
    /// not caller input: Cook persists it with the compiled plan.
    #[arg(skip)]
    pub repository_identity: Option<serde_json::Value>,
    /// Controller-resolved base provenance persisted with the Cook plan.
    #[arg(skip)]
    pub base_resolution: Option<serde_json::Value>,
    /// Issue routing decision persisted in output as cook_issue_resolution.
    #[arg(skip)]
    pub issue_resolution: Option<serde_json::Value>,
    /// PR rework whose task worktree was retired: the handle, branch and PR
    /// head SHA a fresh checkout is re-materialized from (#20271).
    #[arg(skip)]
    pub pull_request_rematerialize: Option<serde_json::Value>,
    /// Captured at CLI ingress when `--prompt -` is used. This survives route
    /// handoff and plan compilation without asking a later phase to reread stdin.
    #[arg(skip)]
    pub prompt_snapshot: Option<CookPromptSnapshot>,
    /// Operator-supplied `--run-id` captured before preview lifecycle binding.
    #[arg(skip)]
    pub requested_run_id: Option<String>,
    /// Operator-supplied `--attempt-run-id` captured before preview lifecycle binding.
    #[arg(skip)]
    pub requested_attempt_run_id: Option<String>,
}

impl AgentTaskCookArgs {
    /// Export the declared lane and run-time budget so every step this Cook
    /// admits carries them in its captured `HOMEBOY_*` environment. An
    /// operator-set HOMEBOY_LAB_BUDGET_SECONDS wins over the derived budget.
    pub(crate) fn export_lab_admission(&self) {
        use homeboy::core::lab_capacity::{LAB_BUDGET_ENV, LAB_PRIORITY_ENV};
        if let Some(priority) = &self.priority {
            std::env::set_var(LAB_PRIORITY_ENV, priority);
        }
        if std::env::var_os(LAB_BUDGET_ENV).is_none() {
            std::env::set_var(
                LAB_BUDGET_ENV,
                self.declared_lab_budget_seconds().to_string(),
            );
        }
    }

    /// Declared Lab budget for one Cook attempt, from timeouts the Cook
    /// already enforces: the provider's wall-clock ceiling (`--timeout-ms`,
    /// extended up to its cap) plus every gate command's
    /// `--gate-timeout-seconds`. Queue ETAs read it as an upper bound.
    pub(crate) fn declared_lab_budget_seconds(&self) -> u64 {
        use homeboy::agents::agent_task_timeout::{
            effective_provider_max_timeout_ms, DEFAULT_PROVIDER_TIMEOUT_MS,
        };
        let base = self
            .dispatch
            .core
            .timeout_ms
            .unwrap_or(DEFAULT_PROVIDER_TIMEOUT_MS);
        let provider_seconds = effective_provider_max_timeout_ms(base, None).div_ceil(1_000);
        let gates = &self.gates;
        let gate_commands = (gates.verify.len()
            + gates.verify_file.len()
            + gates.verify_require_pass.len()
            + gates.verify_require_pass_file.len()
            + gates.private_verify.len()
            + gates.private_verify_file.len()
            + gates.verify_bench.len())
        .max(1) as u64;
        provider_seconds
            .saturating_add(gate_commands.saturating_mul(gates.effective_gate_timeout_seconds()))
    }
}

impl std::ops::Deref for AgentTaskCookArgs {
    type Target = CookOptionValues;

    fn deref(&self) -> &Self::Target {
        &self.dispatch.cook.values
    }
}

impl std::ops::DerefMut for AgentTaskCookArgs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.dispatch.cook.values
    }
}

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct CookPromptSnapshot {
    #[serde(skip)]
    pub content: String,
    pub source: String,
    pub sha256: String,
    pub size_bytes: usize,
}

/// `--publish draft|ready`, shared by Cook and `finalize-pr`.
pub(crate) fn publish_mode_parser(
) -> impl clap::builder::TypedValueParser<Value = homeboy::core::defaults::AgentTaskPublishMode> {
    use clap::builder::TypedValueParser;
    clap::builder::PossibleValuesParser::new(homeboy::core::defaults::AgentTaskPublishMode::VALUES)
        .map(|value| {
            value
                .parse::<homeboy::core::defaults::AgentTaskPublishMode>()
                .expect("possible values parse")
        })
}

fn parse_prepared_base_sha(value: &str) -> Result<String, String> {
    if value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err("prepared Cook base must be a 40-character hexadecimal commit SHA".to_string())
    }
}

pub(crate) fn parse_provider_evidence_input(
    value: &str,
) -> Result<AgentTaskProviderEvidenceInput, String> {
    serde_json::from_str(value).map_err(|error| {
        format!("invalid provider evidence declaration: {error}. {PROVIDER_EVIDENCE_DECLARATION}")
    })
}

#[derive(Args, Clone, Debug)]
#[command(
    long_about = "Apply a patch in a materialized Git workspace. Reads homeboy/agent-task-promotion-apply-request/v1 JSON from stdin and returns homeboy/agent-task-promotion-apply-response/v1 with workspace_path in the command result on stdout."
)]
pub struct PromotionProviderArgs {
    /// Materialized Git workspace in which to apply the patch.
    #[arg(long, value_name = "PATH")]
    pub workspace: String,
}
