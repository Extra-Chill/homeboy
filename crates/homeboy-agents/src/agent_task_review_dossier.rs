use homeboy_engine_primitives::text::short_sha;
use regex::Regex;
use serde::{Deserialize, Serialize};

use homeboy_core::error::{Error, Result};
use homeboy_core::gate::HomeboyGateResult;
use homeboy_core::git::is_conventional_subject;

pub mod delivery_checklist;
mod template;
pub use template::render_review_dossier_for_worktree;

pub const AGENT_TASK_REVIEW_DOSSIER_SCHEMA: &str = "homeboy/agent-task-review-dossier/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskReviewSectionId {
    Summary,
    WhatChanged,
    /// Gate results, reviewer test steps, and the collapsed provenance block.
    Verification,
    /// The `Closes #N` / `Relates to …` lines at the top of the body.
    SourceRelationships,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct AgentTaskReviewProfile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_sections: Vec<AgentTaskReviewSectionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_sections: Vec<AgentTaskReviewSectionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub section_order: Vec<AgentTaskReviewSectionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_sections: Vec<AgentTaskReviewAdditionalSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct AgentTaskReviewAdditionalSection {
    pub id: String,
    pub heading: String,
    pub content: String,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewTestStep {
    pub command: String,
    pub expected: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewEvidence {
    #[serde(deserialize_with = "prose_field")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl AgentTaskReviewEvidence {
    /// Agent-reported evidence as reviewers can use it: a URL a reviewer
    /// cannot open (a local file, a loopback host) is dropped and the summary
    /// stays as text.
    pub fn for_reviewers(mut self) -> Self {
        if self.url.as_deref().is_some_and(|url| {
            validate_reviewer_url("evidence.url", url, "agent evidence").is_err()
        }) {
            self.url = None;
        }
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewVerifiedCommand {
    #[serde(default)]
    pub elapsed_ms: Option<u128>,
    pub command: String,
    /// The gate report's reviewer-facing label; see `gate_label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_execution_outcome:
        Option<homeboy_engine_primitives::test_execution::TestExecutionOutcome>,
    pub candidate_commit: String,
    pub candidate_tree: String,
    pub evidence_ref: String,
    /// Visible gate output published with the review body when no external
    /// artifact service is configured. Private gates never enter this projection.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<u64>,
}

/// A visible gate on the published candidate that failed with the same
/// failure the recorded base reproduces (`accepted_inherited_failure`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewInheritedFailure {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u128>,
    /// The base commit the failure reproduced on.
    pub base_sha: String,
    /// Failing test identities shared with the base, in recorded order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_tests: Vec<String>,
    pub evidence_ref: String,
}

/// A deterministic gate that failed on the published candidate: the reviewer
/// command (or the gate id when the gate is private) and its output tail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewFailedGate {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u128>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicContract {
    pub id: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskExternalUsageStatus {
    Completed,
    UnavailableManualReview,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskExternalUsageEvidence {
    pub status: AgentTaskExternalUsageStatus,
    pub source: String,
    pub limitations: String,
    pub url: String,
}

/// Reviewer-facing evidence required when this change declares a public contract.
/// The contract itself remains generic; callers supply their own ecosystem meaning.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskPublicContractEvidence {
    pub compatibility_impact: String,
    pub external_consumer_impact: String,
    pub external_usage: AgentTaskExternalUsageEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewDossier {
    #[serde(default = "dossier_schema")]
    pub schema: String,
    pub summary: String,
    pub what_changed: Vec<String>,
    /// Operator-supplied reviewer steps (manual finalization). Cook derives its
    /// verification from `verified_commands` and leaves this empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub how_to_test: Vec<AgentTaskReviewTestStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<AgentTaskReviewEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_commands: Vec<AgentTaskReviewVerifiedCommand>,
    /// The durable Cook and the attempt that supplied the published candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cook_run: Option<AgentTaskReviewCookRun>,
    /// Orchestrator-owned failed deterministic gates with their output tails.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_gates: Vec<AgentTaskReviewFailedGate>,
    /// Gates that failed on the candidate and reproduced on the base (#19642).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited_failures: Vec<AgentTaskReviewInheritedFailure>,
    /// Opt-in Cook self-review of the published candidate (#19588): reviewer,
    /// verdict, candidate SHA and findings, open ones included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_review: Option<crate::agent_task_self_review::AgentTaskSelfReview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_public_contracts: Vec<AgentTaskPublicContract>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_contract_evidence: Option<AgentTaskPublicContractEvidence>,
    /// The base the candidate was verified against, and what publication observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_base: Option<AgentTaskReviewVerifiedBase>,
    pub ai_assistance: AgentTaskReviewAiAssistance,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_relationships: Vec<AgentTaskReviewIssueRelationship>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub template_checks: Vec<AgentTaskReviewTemplateCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<AgentTaskReviewOverride>,
    /// Files a remediation attempt changed outside the original candidate's
    /// files and the conflict or gate-failure paths it was dispatched to fix.
    /// Homeboy derives these; a reviewer sees them before anything else in
    /// the change list (#17651).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_of_scope_changes: Vec<String>,
    /// Whether a repro gate proves the issue: it failed on base and passed on
    /// the candidate. Cook always records it; manual finalization omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repro: Option<AgentTaskReviewRepro>,
    /// The agent's per-item delivery accounting against the task's checklist
    /// (#18884). Any `not_delivered` item publishes the PR as a draft with the
    /// Cook status `succeeded_partial`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery: Vec<homeboy_control_plane_contract::CookDeliveryItem>,
    /// The review form's completion verdict when the form validated. Cook
    /// records it; manual finalization omits it (#18931).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<AiReviewCompletion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewCookRun {
    pub cook_id: String,
    pub attempt_run_id: String,
}

/// Repro evidence for a candidate. Only `verified` proves the issue.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskReviewRepro {
    /// No repro gate was declared, so the gates do not prove the issue.
    None,
    /// Every repro gate failed on base and passed on the candidate.
    Verified,
    /// A repro gate did not pass on the candidate (or has no base failure).
    FailedOnCandidate,
    /// An operator verified the remaining acceptance against this candidate.
    OperatorVerified,
}

impl AgentTaskReviewRepro {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Verified => "verified",
            Self::OperatorVerified => "operator_verified",
            Self::FailedOnCandidate => "failed_on_candidate",
        }
    }

    fn reviewer_line(self) -> String {
        let meaning = match self {
            Self::None => "no repro gate was declared, so these gates do not prove the issue",
            Self::Verified => "the repro gate failed on base and passed on the candidate",
            Self::OperatorVerified => {
                "the operator attested that the remaining acceptance passed on this candidate"
            }
            Self::FailedOnCandidate => {
                "the repro gate did not both fail on base and pass on the candidate"
            }
        };
        format!("- repro: {} ({meaning}).", self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewVerifiedBase {
    pub branch: String,
    pub sha: String,
    /// The live base observed immediately before publication, when observable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_sha: Option<String>,
    /// Commits the live base holds beyond `sha` at publication (#17610).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_by: Option<u64>,
    /// How publication reconciled with the target's move (#20389).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_move: Option<crate::agent_task_finalization::PublicationBaseMove>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewAiAssistance {
    pub used: bool,
    pub tool: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cook_seconds: Option<u64>,
    /// The agent's own account of how it contributed (review form `used_for`).
    #[serde(default)]
    pub contribution: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskReviewIssueRelationshipKind {
    Closes,
    /// A same-repository issue the publication works on but has not proved
    /// done; renders `Refs #N` so merging leaves the issue open (#18931).
    Refs,
    RelatesTo,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewIssueRelationship {
    pub kind: AgentTaskReviewIssueRelationshipKind,
    pub reference: String,
    /// An explicit closing instruction from the admitted task, not inferred from its URL.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_close: bool,
}

/// An agent-checked PR template box and the observation supporting it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewTemplateCheck {
    #[serde(deserialize_with = "prose_field")]
    pub label: String,
    #[serde(deserialize_with = "prose_field")]
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskReviewOverrideTarget {
    Summary,
    WhatChanged,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskReviewOverride {
    pub target: AgentTaskReviewOverrideTarget,
    pub value: String,
    pub provenance: String,
}

/// Schema key the agent emits its review form under inside `AgentTaskOutcome.outputs`.
pub const AI_REVIEW_FORM_OUTPUT_KEY: &str = "review_form";
pub const AI_REVIEW_FORM_OUTPUT_SCHEMA: &str = "homeboy/agent-task-review-form/v1";

/// The provider-facing declaration for the reviewer-facing portion of a PR
/// dossier. Homeboy owns the surrounding dossier and uses this form for the
/// prose only an agent can author.
pub fn review_form_output_declaration(
    title_policy: PrTitlePolicy,
) -> crate::agent_task::AgentTaskOutputDeclaration {
    let pr_title = match title_policy {
        PrTitlePolicy::ConventionalCommit => serde_json::json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 256,
            "pattern": conventional_title_pattern(),
            "description": CONVENTIONAL_TITLE_DESCRIPTION,
        }),
        PrTitlePolicy::Plain => serde_json::json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 256,
            "description": PLAIN_TITLE_DESCRIPTION,
        }),
    };
    crate::agent_task::AgentTaskOutputDeclaration {
        name: AI_REVIEW_FORM_OUTPUT_KEY.to_string(),
        required: true,
        schema: AI_REVIEW_FORM_OUTPUT_SCHEMA.to_string(),
        structural_schema: serde_json::json!({
            "type": "object",
            "required": ["pr_title", "summary", "what_changed", "completion"],
            "properties": {
                "pr_title": pr_title,
                "completion": { "type": "string", "enum": ["complete", "incomplete"] },
                "incomplete_reason": { "type": "string" },
                "delivery": { "type": "array", "items": {
                    "type": "object", "required": ["item", "status"], "properties": {
                        "item": { "type": "string" },
                        "status": { "type": "string", "enum": ["delivered", "not_delivered"] },
                        "reason": { "type": "string" }
                    }
                } },
                "used_for": { "type": "string", "description": "Describe the AI's contribution, not the expected result of controller gates." },
                "evidence": { "type": "array", "description": "Describe observed evidence and its limits. An exit-zero command does not establish that tests ran; report skips or deferrals as such and leave controller gate results to Homeboy. Do not commit per-task evidence notes under evidence/ or docs/evidence/ (or elsewhere in the repository). Durable documentation belongs in the relevant docs page.", "items": {
                    "type": "object", "required": ["summary"], "properties": {
                        "summary": { "type": "string" }, "url": { "type": "string" }
                    }
                } },
                "evidence_required": { "type": "boolean" },
                "template_checks": { "type": "array", "description": "Optional PR template boxes you actually checked. Use the exact box label (without the checkbox marker) and name the evidence you observed. Omit unchecked or unsupported boxes.", "items": {
                    "type": "object", "required": ["label", "evidence"], "properties": {
                        "label": { "type": "string" }, "evidence": { "type": "string" }
                    }
                } },
                "summary": { "type": "string" },
                "what_changed": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1
                }
            }
        }),
        max_bytes: None,
        evidence_relationship: None,
    }
}

const CONVENTIONAL_TITLE_DESCRIPTION: &str = "Conventional commit subject: feat/fix/refactor/docs/chore/test/perf/ci/build, optional (scope) and !, then `: ` and a specific subject. The type drives the release bump (feat = minor, ! = major, otherwise patch).";
const PLAIN_TITLE_DESCRIPTION: &str = "A plain, specific sentence naming the change, in this repository's own commit-title style (no conventional-commit type prefix).";

/// How the review form's `pr_title` must be shaped. The rule comes from the
/// target component's release policy: only components whose releases derive
/// version bumps from commit subjects require conventional-commit titles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrTitlePolicy {
    /// `type(scope)?!?: subject`; the title becomes a release-driving commit.
    ConventionalCommit,
    /// A non-empty, specific, single-line subject in the repository's style.
    Plain,
}

impl PrTitlePolicy {
    /// A configured `changelog_target` declares Homeboy's release-generated
    /// changelog policy, and a CI-owned release runs Homeboy's release
    /// workflow: both derive the bump from conventional-commit subjects.
    /// Without either policy, titles follow the repository's own style.
    pub fn for_component(component: Option<&homeboy_core::component::Component>) -> Self {
        if component.is_some_and(|component| {
            component.changelog_target.is_some() || component.release.ci_owns_release()
        }) {
            Self::ConventionalCommit
        } else {
            Self::Plain
        }
    }

    /// The policy a declared review form carries: its `pr_title` schema
    /// declares the conventional pattern exactly when the rule applies.
    pub fn from_declaration(declaration: &crate::agent_task::AgentTaskOutputDeclaration) -> Self {
        if declaration
            .structural_schema
            .pointer("/properties/pr_title/pattern")
            .is_some()
        {
            Self::ConventionalCommit
        } else {
            Self::Plain
        }
    }

    /// The policy declared on a request's review form. Requests without a
    /// review-form declaration predate component-derived titles and keep the
    /// conventional rule they were admitted under.
    pub fn from_declarations(
        declarations: &[crate::agent_task::AgentTaskOutputDeclaration],
    ) -> Self {
        declarations
            .iter()
            .find(|declaration| {
                declaration.name == AI_REVIEW_FORM_OUTPUT_KEY
                    && declaration.schema == AI_REVIEW_FORM_OUTPUT_SCHEMA
            })
            .map(Self::from_declaration)
            .unwrap_or(Self::ConventionalCommit)
    }

    /// The policy declared on a Cook plan's first finalizing task.
    pub fn from_plan(plan: &crate::agent_task_schedule::AgentTaskPlan) -> Self {
        plan.tasks
            .first()
            .map(|request| Self::from_declarations(&request.output_declarations))
            .unwrap_or(Self::ConventionalCommit)
    }

    /// Whether `title` (already known specific and single-line) satisfies the rule.
    pub fn accepts(self, title: &str) -> bool {
        match self {
            Self::ConventionalCommit => is_conventional_subject(title),
            Self::Plain => !title.trim().is_empty(),
        }
    }

    /// Why a title failed this rule, for agent and operator feedback.
    pub fn violation(self) -> &'static str {
        match self {
            Self::ConventionalCommit => "pr_title must be a conventional commit subject using feat/fix/refactor/docs/chore/test/perf/ci/build, optional scope and !, then : and a non-empty title; its type drives the release bump (feat → minor, `!` → major, otherwise patch)",
            Self::Plain => "pr_title must be a non-empty, specific subject",
        }
    }
}

/// The conventional-subject rule `validate` enforces, declared in the schema
/// the agent reads so its first title already satisfies it.
fn conventional_title_pattern() -> String {
    format!(
        r"^({})(\([^)]+\))?!?: .*\S",
        homeboy_core::git::CONVENTIONAL_COMMIT_TYPES.join("|")
    )
}

/// The single AI-authored "form" — every non-deterministic slot of the review
/// dossier, including task-specific measurements. The orchestrator owns
/// AI-assistance tool/model, gate labels, how-to-test, source relationships, the section
/// skeleton). The agent fills this once and returns it via
/// `AgentTaskOutcome.outputs["review_form"]`; it is the only reviewer-facing
/// prose the model authors.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AiFilledReviewForm {
    /// Concrete AI contribution, retained alongside controller-owned attribution.
    #[serde(default, deserialize_with = "prose_field")]
    pub used_for: String,
    /// Measurements, before/after observations and repro results requested by the task.
    #[serde(default)]
    pub evidence: Vec<AgentTaskReviewEvidence>,
    #[serde(default)]
    pub evidence_required: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub template_checks: Vec<AgentTaskReviewTemplateCheck>,
    /// Specific title of the verified change, rather than a task or repository label.
    #[serde(default)]
    pub pr_title: String,
    /// What is changing in this PR and why.
    #[serde(deserialize_with = "prose_field")]
    pub summary: String,
    /// Bullet points of the concrete changes.
    #[serde(default, deserialize_with = "prose_lines")]
    pub what_changed: Vec<String>,
    /// The agent's own verdict on whether the requested task is done. Gates
    /// prove the repository still passes, not that the task was completed;
    /// only the agent can declare that, and it must do so structurally rather
    /// than in prose (#16051). Absent means the form is incomplete, and so
    /// does any value other than the two verdicts (#16441).
    #[serde(
        default,
        deserialize_with = "completion_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub completion: Option<AiReviewCompletion>,
    /// Why the task is not complete. Required when `completion` is `incomplete`.
    #[serde(
        default,
        deserialize_with = "prose_field",
        skip_serializing_if = "String::is_empty"
    )]
    pub incomplete_reason: String,
    /// Per-item `delivered` / `not_delivered` accounting against the task's
    /// checklist; a `not_delivered` item names its reason (#18884).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery: Vec<homeboy_control_plane_contract::CookDeliveryItem>,
}

/// Agent-declared completion of the requested task.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AiReviewCompletion {
    Complete,
    Incomplete,
}

/// Accept a prose field as either a string or a list of strings.
///
/// A model asked for "a compatibility assessment" reasonably answers with
/// bullets, and one asked for "change bullets" reasonably answers with a
/// paragraph. Neither is garbage: it is the agent's own content in the shape it
/// found natural. Refusing it on type alone discarded an entire verified
/// candidate -- the patch was applied and the deterministic gates never ran,
/// because the parse error short-circuits before the review-form nudge loop can
/// see it. Reporting shape is not worth a thrown-away cook. (#12386)
///
/// The same applies to line breaks: the dossier renders these fields as
/// single-line prose and `validate` refuses newlines and control characters,
/// so a multi-paragraph summary or a list answer must be normalized here rather
/// than rejected at promotion after the candidate is already verified. (#15397)
fn prose_field<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Prose {
        One(String),
        Many(Vec<String>),
    }

    Ok(match Prose::deserialize(deserializer)? {
        Prose::One(text) => single_line_prose(&text),
        Prose::Many(entries) => single_line_prose(&entries.join(" ")),
    })
}

/// Read a `completion` that is neither verdict as absent, which `validate`
/// already refuses as an incomplete form. A prose answer in this enum slot is
/// the same shape mistake #12386 tolerates for the prose fields: it must reach
/// the review-form loop as a gap rather than fail the parse and discard a
/// verified candidate along with the form's other content (#16441).
fn completion_field<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<AiReviewCompletion>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(AiReviewCompletion::deserialize(serde_json::Value::deserialize(deserializer)?).ok())
}

/// Collapse line breaks, control characters, and whitespace runs into single
/// spaces, and entity-escape the `<` of comment and closing-tag openers.
/// Prose about a markup change (`<!-- wp:x /-->`, `</div>`) keeps its content:
/// it renders as `<` in running text (inside a code span the entity shows
/// literally), and the raw body never carries a comment marker or closing
/// markup for `validate` to refuse after the candidate is verified (#16523).
fn single_line_prose(text: &str) -> String {
    text.split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace("<!--", "&lt;!--")
        .replace("</", "&lt;/")
}

/// The inverse shape for a list field: accept a single string as one entry.
///
/// Blank entries are dropped so a stray trailing newline cannot masquerade as a
/// bullet; `validate` already refuses a list with no non-empty entries, and it
/// should keep refusing that rather than seeing a list of empty strings.
fn prose_lines<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lines {
        One(String),
        Many(Vec<String>),
    }

    let entries = match Lines::deserialize(deserializer)? {
        Lines::One(text) => text.lines().map(str::to_string).collect(),
        Lines::Many(entries) => entries,
    };
    Ok(entries
        .iter()
        .map(|entry| single_line_prose(entry))
        .filter(|entry| !entry.is_empty())
        .collect())
}

impl AiFilledReviewForm {
    /// Parse the form the agent emitted under `outputs["review_form"]`.
    ///
    /// Returns `Ok(None)` when the key is absent (the agent did not emit a
    /// form at all — the loop treats that like a red gate and nudges a retry).
    /// A present-but-malformed value is a hard parse error so a garbage form
    /// is never silently rendered.
    pub fn from_outcome_outputs(outputs: &serde_json::Value) -> Result<Option<Self>> {
        let Some(value) = outputs.get(AI_REVIEW_FORM_OUTPUT_KEY) else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let form: Self = serde_json::from_value(value.clone()).map_err(|error| {
            // A shape error here costs the whole cook, so the message has to be
            // enough to fix it in one attempt rather than "malformed". (#12386)
            Error::validation_invalid_argument(
                "review_form",
                format!(
                    "agent-emitted review_form is malformed: {error}. {}",
                    Self::requirement_feedback()
                ),
                None,
                None,
            )
        })?;
        Ok(Some(form))
    }

    /// The validation requirements of a complete form, used in validation
    /// errors and carried as `inputs.cook_loop.review_form_feedback` data.
    pub fn requirement_feedback() -> &'static str {
        // A validation fact about the declared output schema, not agent
        // instructions: Homeboy authors no agent-facing prose (#15818).
        "A valid `review_form` has non-empty `pr_title` (single line, at most 256 characters, specific to the change), \
`summary`, `what_changed` (a non-empty list), and `completion` \
(`complete` or `incomplete`; `incomplete` requires a non-empty `incomplete_reason`). Each optional `delivery` entry names a non-empty `item` \
and a `status` of `delivered` or `not_delivered`; `not_delivered` requires a non-empty `reason`. `pr_title` follows the declared `review_form` schema for the repository."
    }

    /// The agent's title when it is a specific, bounded, single line, whether
    /// or not it follows the conventional-subject contract. A held draft uses
    /// it so a title-only form failure still publishes the agent's own words.
    pub fn specific_title(&self) -> Option<&str> {
        let title = self.pr_title.trim();
        let generic = title.is_empty()
            || title.chars().count() > 256
            || title != self.pr_title
            || title.chars().any(char::is_control)
            || title.contains("<!--")
            || title.contains("</")
            || matches!(
                title.to_ascii_lowercase().as_str(),
                "n/a" | "na" | "none" | "tbd" | "untitled" | "pr title" | "title"
            )
            || (title.starts_with("Cook ") && title.split_whitespace().count() == 2);
        (!generic).then_some(title)
    }

    /// Validate that the agent filled every required slot with real content.
    /// `Err` carries actionable, agent-facing feedback for the nudge loop.
    pub fn validate(&self, title_policy: PrTitlePolicy) -> Result<()> {
        let Some(title) = self.specific_title() else {
            return Err(review_form_gap("review_form.pr_title", "pr_title must be a specific, bounded, single-line title for the actual change (not a placeholder or generic Cook title)"));
        };
        if !title_policy.accepts(title) {
            return Err(review_form_gap(
                "review_form.pr_title",
                title_policy.violation(),
            ));
        }
        if self.summary.trim().is_empty() {
            return Err(review_form_gap("review_form.summary", "summary is empty"));
        }
        if self
            .what_changed
            .iter()
            .all(|entry| entry.trim().is_empty())
        {
            return Err(review_form_gap(
                "review_form.what_changed",
                "what_changed has no non-empty entries",
            ));
        }
        match self.completion {
            None => {
                return Err(review_form_gap(
                    "review_form.completion",
                    "completion is missing; it must be `complete` or `incomplete`",
                ));
            }
            Some(AiReviewCompletion::Incomplete) if self.incomplete_reason.trim().is_empty() => {
                return Err(review_form_gap(
                    "review_form.incomplete_reason",
                    "incomplete_reason is empty; an incomplete form must say what is unfinished",
                ));
            }
            _ => {}
        }
        for item in &self.delivery {
            if item.item.trim().is_empty() {
                return Err(review_form_gap(
                    "review_form.delivery",
                    "a delivery entry has an empty item",
                ));
            }
            if !item.is_delivered()
                && item
                    .reason
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(review_form_gap(
                    "review_form.delivery",
                    "a not_delivered entry must name its reason",
                ));
            }
        }
        Ok(())
    }

    /// The agent's declared reason the task is unfinished, when it declared
    /// the task incomplete.
    pub fn incomplete_reason(&self) -> Option<&str> {
        (self.completion == Some(AiReviewCompletion::Incomplete))
            .then_some(self.incomplete_reason.trim())
    }

    /// Refuse publication of a form whose author declared the task incomplete.
    /// A green gate proves only that the repository still passes; it cannot
    /// overrule the agent's own report that the task is unfinished (#16051).
    pub fn ensure_publishable(&self) -> Result<()> {
        match self.incomplete_reason() {
            Some(reason) => Err(Error::validation_invalid_argument(
                "review_form.completion",
                format!(
                    "the review form declares the task incomplete, so the candidate is not published: {reason}"
                ),
                None,
                None,
            )),
            None => Ok(()),
        }
    }

    pub fn verify_against_promotion(
        &self,
        promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
    ) -> Result<Vec<AgentTaskReviewVerifiedCommand>> {
        // Agent-authored claims are optional metadata. They must not override or
        // invalidate the authenticated gate evidence below.
        Ok(verified_commands_from_promotion(promotion))
    }
}

pub(crate) fn verified_commands_from_promotion(
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
) -> Vec<AgentTaskReviewVerifiedCommand> {
    promotion
        .visible_successful_candidate_gates()
        .filter_map(|gate| {
            let command = gate.invocation().ok()?.reviewer_command();
            let candidate = gate.candidate_checkout.as_ref()?;
            let test_evidence = gate.test_evidence();
            let counts = test_evidence.counts;
            Some(AgentTaskReviewVerifiedCommand {
                elapsed_ms: gate.verdict.as_ref().map(|verdict| verdict.elapsed_ms),
                command,
                label: gate.label.clone(),
                status: "succeeded".to_string(),
                test_execution_outcome: test_evidence.outcome,
                candidate_commit: candidate.commit.clone(),
                candidate_tree: candidate.tree.clone(),
                evidence_ref: gate.id.clone(),
                output: published_gate_output(&gate.stdout, &gate.stderr),
                total: counts.map(|counts| counts.total),
                passed: counts.map(|counts| counts.passed),
                failed: counts.map(|counts| counts.failed),
                ignored: counts.and_then(|counts| counts.ignored),
            })
        })
        .collect()
}

/// Every visible candidate gate that ended `accepted_inherited_failure`, with
/// the failing tests it shares with the base.
pub(crate) fn inherited_failures_from_promotion(
    promotion: &crate::agent_task_promotion::AgentTaskPromotionReport,
) -> Vec<AgentTaskReviewInheritedFailure> {
    promotion
        .visible_inherited_failure_candidate_gates()
        .filter_map(|gate| {
            let command = gate.invocation().ok()?.reviewer_command();
            let comparison = gate.baseline_comparison.as_ref();
            let attributed = comparison
                .and_then(|comparison| comparison.failure_attribution.as_ref())
                .map(|attribution| attribution.inherited_failures.clone())
                .filter(|tests| !tests.is_empty());
            let failing_tests = attributed.unwrap_or_else(|| {
                gate.failure_evidence
                    .iter()
                    .flat_map(|evidence| evidence.failed_tests.iter())
                    .map(|test| test.id.clone())
                    .collect()
            });
            Some(AgentTaskReviewInheritedFailure {
                command,
                label: gate.label.clone(),
                elapsed_ms: gate.verdict.as_ref().map(|verdict| verdict.elapsed_ms),
                base_sha: comparison
                    .map(|comparison| comparison.base_ref.clone())
                    .unwrap_or_default(),
                failing_tests,
                evidence_ref: gate.id.clone(),
            })
        })
        .collect()
}

fn review_form_gap(field: &str, problem: &str) -> Error {
    Error::validation_invalid_argument(
        field,
        format!("{problem}. {}", AiFilledReviewForm::requirement_feedback()),
        None,
        None,
    )
}

/// Compose the deterministic AI-assistance tool disclosure for a generated PR.
///
/// The tool string is orchestrator-owned (not AI-authored), which makes it the
/// honest place to attribute the orchestrator that actually drove the change.
/// Every PR Homeboy opens names Homeboy as the harness, wrapping the underlying
/// provider disclosure: `Homeboy (Pi / openai/gpt-5.6-terra)`.
///
/// If the provider disclosure is already Homeboy-attributed (idempotent) or
/// empty, it is passed through unchanged.
pub fn homeboy_tool_disclosure(provider_disclosure: &str) -> String {
    let provider = provider_disclosure.trim();
    if provider.is_empty() || provider.starts_with("Homeboy") {
        return provider.to_string();
    }
    format!("Homeboy ({provider})")
}

const VERIFICATION_REQUIRED: &str = "Verification requires a candidate-bound gate, --test-step COMMAND=>EXPECTED, a recorded targeted command, or a manual reviewer instruction";

pub fn default_profile() -> AgentTaskReviewProfile {
    AgentTaskReviewProfile {
        required_sections: vec![
            AgentTaskReviewSectionId::Summary,
            AgentTaskReviewSectionId::WhatChanged,
            AgentTaskReviewSectionId::Verification,
        ],
        ..Default::default()
    }
}

/// The component's portable config is the only profile source. Invalid portable
/// config therefore fails finalization instead of being mistaken for profile absence.
pub fn resolve_review_profile(
    component_id: Option<&str>,
    path: &str,
) -> Result<AgentTaskReviewProfile> {
    if let Some(component_id) = component_id {
        homeboy_core::component::load(component_id)?;
    }
    let component = homeboy_core::component::resolve_effective(component_id, Some(path), None)?;
    // The component model carries the profile opaquely as JSON; deserialize it
    // here (the agent-task layer owns the profile schema). A present-but-invalid
    // profile fails finalization instead of being mistaken for profile absence.
    let profile = match component.review_profile {
        Some(value) => serde_json::from_value(value).map_err(|error| {
            homeboy_core::Error::validation_invalid_json(
                error,
                Some("parse component review profile".to_string()),
                None,
            )
        })?,
        None => default_profile(),
    };
    validate_profile(&profile)?;
    Ok(profile)
}

pub fn validate_profile(profile: &AgentTaskReviewProfile) -> Result<()> {
    unique_sections("required_sections", &profile.required_sections)?;
    unique_sections("hidden_sections", &profile.hidden_sections)?;
    unique_sections("section_order", &profile.section_order)?;
    if profile
        .required_sections
        .iter()
        .any(|id| profile.hidden_sections.contains(id))
    {
        return invalid(
            "review_profile",
            "required and hidden sections cannot conflict",
        );
    }
    if profile
        .hidden_sections
        .contains(&AgentTaskReviewSectionId::Verification)
    {
        return invalid(
            "review_profile",
            "Verification cannot be hidden from generated PRs",
        );
    }
    let mut additional = std::collections::BTreeSet::new();
    for section in &profile.additional_sections {
        scalar("review_profile.additional_sections.id", &section.id)?;
        scalar(
            "review_profile.additional_sections.heading",
            &section.heading,
        )?;
        scalar(
            "review_profile.additional_sections.content",
            &section.content,
        )?;
        if !additional.insert(section.id.clone()) {
            return invalid(
                "review_profile.additional_sections",
                "additional section IDs must be unique",
            );
        }
        if builtin_section_name(&section.id) {
            return invalid(
                "review_profile.additional_sections",
                "additional section IDs cannot collide with built-in sections",
            );
        }
        if section.required && section.content.is_empty() {
            return invalid(
                "review_profile.additional_sections",
                "required additional sections need content",
            );
        }
    }
    Ok(())
}

impl AgentTaskReviewDossier {
    pub(crate) fn validate_preflight_for_publication(
        &self,
        profile: &AgentTaskReviewProfile,
        draft: bool,
    ) -> Result<()> {
        validate_profile(profile)?;
        let mut gaps = Vec::new();
        let mut missing = |field: &str, message: &str| {
            gaps.push((field.to_string(), message.to_string()));
        };
        if self.schema != AGENT_TASK_REVIEW_DOSSIER_SCHEMA {
            missing("schema", "review dossier schema is not supported");
        }
        if self.summary.trim().is_empty() {
            missing("summary", "summary is required");
        }
        if self
            .what_changed
            .iter()
            .all(|value| value.trim().is_empty())
        {
            missing("what_changed", "what changed is required");
        }
        if !draft && self.how_to_test.is_empty() && self.verified_commands.is_empty() {
            missing("how_to_test", VERIFICATION_REQUIRED);
        }
        for (index, step) in self.how_to_test.iter().enumerate() {
            if step.command.trim().is_empty() || step.expected.trim().is_empty() {
                missing(
                    &format!("how_to_test[{index}]"),
                    "each test step needs a runnable command and expected result",
                );
            } else if !reviewer_runnable_command(&step.command) {
                missing(
                    &format!("how_to_test[{index}].command"),
                    "test commands must be reviewer-runnable and cannot contain operator-only references",
                );
            }
        }
        if !self.changed_public_contracts.is_empty() && self.public_contract_evidence.is_none() {
            missing(
                "public_contract_evidence",
                "declared public contracts require compatibility, external-consumer, and external-usage evidence",
            );
        }
        if self.changed_public_contracts.is_empty() && self.public_contract_evidence.is_some() {
            missing(
                "public_contract_evidence",
                "public-contract evidence requires a declared changed public contract",
            );
        }
        if gaps.is_empty() {
            return Ok(());
        }
        Err(Error::validation_invalid_argument(
            "review_dossier",
            format!(
                "review dossier validation failed with {} independent error(s)",
                gaps.len()
            ),
            None,
            Some(
                gaps.iter()
                    .map(|(field, message)| format!("{field}: {message}"))
                    .collect(),
            ),
        ))
    }

    pub fn apply_overrides(&mut self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for override_ in &self.overrides {
            scalar("review_dossier.override.value", &override_.value)?;
            scalar("review_dossier.override.provenance", &override_.provenance)?;
            if !seen.insert(override_.target.clone()) {
                return invalid(
                    "review_dossier.overrides",
                    "each override target may be set once",
                );
            }
            match override_.target {
                AgentTaskReviewOverrideTarget::Summary => self.summary = override_.value.clone(),
                AgentTaskReviewOverrideTarget::WhatChanged => {
                    self.what_changed = vec![override_.value.clone()]
                }
            }
        }
        Ok(())
    }

    pub fn validate(&self, profile: &AgentTaskReviewProfile) -> Result<()> {
        self.validate_for_publication(profile, false)
    }

    pub(crate) fn validate_for_publication(
        &self,
        profile: &AgentTaskReviewProfile,
        draft: bool,
    ) -> Result<()> {
        validate_profile(profile)?;
        if self.schema != AGENT_TASK_REVIEW_DOSSIER_SCHEMA {
            return invalid("schema", "review dossier schema is not supported");
        }
        scalar("summary", &self.summary)?;
        for value in &self.what_changed {
            scalar("what_changed", value)?;
        }
        for step in &self.how_to_test {
            scalar("how_to_test.command", &step.command)?;
            scalar("how_to_test.expected", &step.expected)?;
            if step.command.trim().is_empty() || step.expected.trim().is_empty() {
                return invalid(
                    "how_to_test",
                    "each test step needs a runnable command and expected result",
                );
            }
            if !reviewer_runnable_command(&step.command) {
                return invalid(
                    "how_to_test.command",
                    "test commands must be reviewer-runnable and cannot contain operator-only references",
                );
            }
        }
        if let Some(base) = &self.verified_base {
            scalar("verified_base.branch", &base.branch)?;
            scalar("verified_base.sha", &base.sha)?;
            if let Some(observed) = &base.publication_sha {
                scalar("verified_base.publication_sha", observed)?;
            }
        }
        for (index, evidence) in self.evidence.iter().enumerate() {
            scalar("evidence.summary", &evidence.summary)?;
            if let Some(url) = &evidence.url {
                validate_reviewer_url(
                    &format!("evidence[{index}].url"),
                    url,
                    &format!("review dossier evidence summary `{}`", evidence.summary),
                )?;
            }
        }
        for contract in &self.changed_public_contracts {
            scalar("changed_public_contracts.id", &contract.id)?;
            scalar("changed_public_contracts.summary", &contract.summary)?;
            if contract.id.trim().is_empty() || contract.summary.trim().is_empty() {
                return invalid(
                    "changed_public_contracts",
                    "each declared public contract needs an identifier and summary",
                );
            }
        }
        match (&self.changed_public_contracts[..], &self.public_contract_evidence) {
            ([], Some(_)) => {
                return invalid(
                    "public_contract_evidence",
                    "public-contract evidence requires a declared changed public contract",
                )
            }
            (contracts, None) if !contracts.is_empty() => {
                return invalid(
                    "public_contract_evidence",
                    "declared public contracts require compatibility, external-consumer, and external-usage evidence",
                )
            }
            (_, Some(evidence)) => {
                scalar(
                    "public_contract_evidence.compatibility_impact",
                    &evidence.compatibility_impact,
                )?;
                scalar(
                    "public_contract_evidence.external_consumer_impact",
                    &evidence.external_consumer_impact,
                )?;
                scalar("public_contract_evidence.external_usage.source", &evidence.external_usage.source)?;
                scalar("public_contract_evidence.external_usage.limitations", &evidence.external_usage.limitations)?;
                validate_reviewer_url(
                    "public_contract_evidence.external_usage.url",
                    &evidence.external_usage.url,
                    &format!(
                        "public-contract external usage source `{}`",
                        evidence.external_usage.source
                    ),
                )?;
                if evidence.compatibility_impact.trim().is_empty()
                    || evidence.external_consumer_impact.trim().is_empty()
                    || evidence.external_usage.source.trim().is_empty()
                    || evidence.external_usage.limitations.trim().is_empty()
                {
                    return invalid(
                        "public_contract_evidence",
                        "public-contract evidence requires non-empty compatibility impact, external-consumer impact, usage source, and usage limitations",
                    );
                }
            }
            _ => {}
        }
        for relationship in &self.source_relationships {
            validate_issue_relationship(relationship)?;
        }
        if required(profile, AgentTaskReviewSectionId::Summary) && self.summary.is_empty() {
            return invalid("summary", "summary is required");
        }
        if required(profile, AgentTaskReviewSectionId::WhatChanged) && self.what_changed.is_empty()
        {
            return invalid("what_changed", "what changed is required");
        }
        if !draft && self.how_to_test.is_empty() && self.verified_commands.is_empty() {
            return invalid("how_to_test", VERIFICATION_REQUIRED);
        }
        Ok(())
    }
}

/// Upper bound on the reviewer-facing gate description, in characters.
const GATE_EVIDENCE_SUMMARY_MAX_CHARS: usize = 240;

/// Reviewer-facing, single-line projection of a gate that has no
/// candidate-bound verified command (manual finalization). Gate `name` is a
/// positional id (`gate-1`) that is meaningless to a reviewer, so the
/// reveal-policy-safe `summary` is preferred. The durable gate record keeps the
/// exact executable bytes; this label must satisfy the dossier's scalar
/// contract, so a multi-line `--verify-file` program is flattened and bounded
/// here rather than rejected at finalization. (#15312)
fn gate_evidence_summary(gate: &HomeboyGateResult) -> String {
    // Shell gates routinely contain `</dev/null`; break markup openers so the
    // label cannot close or open reviewer-body markup, without dropping text.
    let summary = single_line_prose(&gate.summary)
        .replace("<!--", "<! --")
        .replace("</", "< /");
    if summary.is_empty() {
        return format!("{}: {:?}", single_line_prose(&gate.name), gate.status);
    }
    let summary = if summary.chars().count() > GATE_EVIDENCE_SUMMARY_MAX_CHARS {
        let truncated: String = summary
            .chars()
            .take(GATE_EVIDENCE_SUMMARY_MAX_CHARS - 1)
            .collect();
        format!("{}…", truncated.trim_end())
    } else {
        summary
    };
    if gate.status == homeboy_core::gate::HomeboyGateStatus::Passed
        && gate.evidence.get("test_execution_outcome").is_some()
    {
        return summary;
    }
    format!("{summary} ({:?})", gate.status)
}

/// Add the reviewer-resolvable evidence finalization knows about. A gate that
/// already renders as a candidate-bound verified command is not restated.
pub fn enrich_dossier(
    dossier: &mut AgentTaskReviewDossier,
    artifact_refs: &[String],
    gates: &[HomeboyGateResult],
) {
    // Durable/operator evidence can be hydrated before finalization. Keep it in
    // the run report, but do not carry operator-only URLs into the reviewer form.
    dossier
        .evidence
        .retain(|evidence| !evidence.url.as_deref().is_some_and(operator_only_reference));
    if dossier.verified_commands.is_empty() {
        for gate in gates {
            dossier.evidence.push(AgentTaskReviewEvidence {
                summary: gate_evidence_summary(gate),
                url: None,
            });
        }
    }
    for command in &mut dossier.verified_commands {
        // Publication may supply a retained run artifact URL even when the
        // original gate record only carries its internal id.
        if !is_reviewer_url(&command.evidence_ref) {
            if let Some(reference) = artifact_refs.iter().find(|url| is_reviewer_url(url)) {
                command.evidence_ref = reference.clone();
            }
        }
    }
    for reference in artifact_refs {
        if is_reviewer_url(reference) {
            dossier.evidence.push(AgentTaskReviewEvidence {
                summary: "Supporting evidence".to_string(),
                url: Some(reference.clone()),
            });
        }
    }
    dossier
        .evidence
        .sort_by(|a, b| a.summary.cmp(&b.summary).then(a.url.cmp(&b.url)));
    dossier.evidence.dedup();
}

/// Render the PR body:
///
/// Closing references first, so the body leads with the task it fixes (#20438),
/// then summary, changes, verification, optional additional test steps, AI
/// assistance and evidence. Gate programs stay in retained evidence.
pub fn render_review_dossier(
    dossier: &AgentTaskReviewDossier,
    profile: &AgentTaskReviewProfile,
) -> String {
    let hidden = |id: &AgentTaskReviewSectionId| profile.hidden_sections.contains(id);
    let mut blocks = Vec::new();
    for id in ordered_sections(profile) {
        if hidden(&id) {
            continue;
        }
        let section = match id {
            AgentTaskReviewSectionId::Summary if !dossier.summary.is_empty() => {
                Some(("Summary", render_summary(dossier)))
            }
            AgentTaskReviewSectionId::WhatChanged if !dossier.what_changed.is_empty() => {
                let mut changes = dossier.what_changed.clone();
                let mut seen = std::collections::BTreeSet::new();
                changes.retain(|change| seen.insert(change.clone()));
                Some(("What changed", bullets(&changes)))
            }

            AgentTaskReviewSectionId::Verification => {
                render_verification(dossier).map(|content| ("Verification", content))
            }
            _ => None,
        };
        if let Some((heading, content)) = section {
            if !content.trim().is_empty() {
                blocks.push(format!("## {heading}\n{content}"));
            }
        }
    }
    if dossier.cook_run.is_some() && hidden(&AgentTaskReviewSectionId::Verification) {
        blocks.extend(render_cook_run(dossier));
    }
    for section in &profile.additional_sections {
        if !section.content.is_empty() {
            blocks.push(format!(
                "## {}\n{}",
                prose(&section.heading),
                prose(&section.content)
            ));
        }
    }
    if let Some(steps) = render_manual_test_steps(dossier) {
        blocks.push(format!("## How to test\n{steps}"));
    }
    if !dossier.out_of_scope_changes.is_empty() {
        let files = dossier
            .out_of_scope_changes
            .iter()
            .map(|file| format!("`{}`", code(file)))
            .collect::<Vec<_>>();
        blocks.push(format!(
            "## Out-of-scope changes\nA remediation attempt changed files outside the original candidate and the paths it was asked to fix:\n{}",
            bullets(&files)
        ));
    }
    if let Some(review) = dossier.self_review.as_ref() {
        blocks.push(render_self_review(review));
    }
    if !dossier.delivery.is_empty() {
        blocks.push(format!(
            "## Delivery\n{}",
            render_delivery(&dossier.delivery)
        ));
    }
    let evidence = render_evidence(&dossier.evidence);
    let evidence = if !evidence.is_empty() {
        evidence
    } else if !dossier.verified_commands.is_empty() {
        "Candidate-bound command evidence is linked under Verification.".to_string()
    } else {
        "Evidence is missing: no measurements, before/after observations or repro results were supplied.".to_string()
    };
    blocks.push(format!("## Evidence\n{evidence}"));
    if dossier.ai_assistance.used {
        blocks.push(render_ai_disclosure(&dossier.ai_assistance));
    }
    if !hidden(&AgentTaskReviewSectionId::SourceRelationships)
        && !dossier.source_relationships.is_empty()
    {
        blocks.insert(
            0,
            render_source_relationships(&dossier.source_relationships),
        );
    }
    blocks.join("\n\n") + "\n"
}

/// The self-review block: reviewer, candidate, verdict, then findings.
fn render_self_review(review: &crate::agent_task_self_review::AgentTaskSelfReview) -> String {
    let label = |value: serde_json::Result<serde_json::Value>| {
        value
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default()
    };
    let mut lines = vec![format!(
        "Reviewer `{}` on candidate `{}`: {} ({}).",
        code(&review.reviewer),
        code(&review.candidate_sha),
        label(serde_json::to_value(review.verdict)),
        label(serde_json::to_value(review.execution)),
    )];
    if let Some(reason) = review
        .reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
    {
        lines.push(prose(reason.trim()));
    }
    let findings = review
        .finding_lines()
        .iter()
        .map(|line| prose(line))
        .collect::<Vec<_>>();
    if !findings.is_empty() {
        lines.push(bullets(&findings));
    }
    format!("## Self-review\n{}", lines.join("\n"))
}

fn render_manual_test_steps(dossier: &AgentTaskReviewDossier) -> Option<String> {
    let steps = dossier
        .how_to_test
        .iter()
        .filter(|step| reviewer_runnable_command(&step.command))
        .filter(|step| {
            !dossier
                .verified_commands
                .iter()
                .any(|gate| gate.command.trim() == step.command.trim())
        })
        .map(|step| {
            format!(
                "- {}; expect {}.",
                render_command(&step.command),
                prose(&step.expected)
            )
        })
        .collect::<Vec<_>>();
    (!steps.is_empty()).then(|| steps.join("\n"))
}

fn render_summary(dossier: &AgentTaskReviewDossier) -> String {
    use homeboy_engine_primitives::test_execution::TestExecutionOutcome::*;

    let mut summary = prose(&dossier.summary);
    if dossier
        .verified_commands
        .iter()
        .any(|command| matches!(command.test_execution_outcome, Some(Skipped | Deferred)))
    {
        summary.push_str("\n\nSome gates skipped or deferred test execution. See the recorded gate outcomes for controller verification.");
    }
    summary
}

fn render_delivery(items: &[homeboy_control_plane_contract::CookDeliveryItem]) -> String {
    items
        .iter()
        .map(|item| match item.reason.as_deref().map(str::trim) {
            _ if item.is_delivered() => format!("- Delivered: {}", prose(item.item.trim())),
            Some(reason) if !reason.is_empty() => format!(
                "- Not delivered: {} ({})",
                prose(item.item.trim()),
                prose(reason)
            ),
            _ => format!("- Not delivered: {}", prose(item.item.trim())),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl AgentTaskReviewDossier {
    /// Whether the agent reported any task item as not delivered (#18884).
    pub fn has_undelivered_items(&self) -> bool {
        self.delivery.iter().any(|item| !item.is_delivered())
    }
}

pub(crate) fn render_source_relationships(
    relationships: &[AgentTaskReviewIssueRelationship],
) -> String {
    relationships
        .iter()
        .map(|item| {
            format!(
                "{} {}",
                match item.kind {
                    AgentTaskReviewIssueRelationshipKind::Closes => "Closes",
                    AgentTaskReviewIssueRelationshipKind::Refs => "Refs",
                    AgentTaskReviewIssueRelationshipKind::RelatesTo => "Relates to",
                },
                relationship_reference(&item.reference)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove routing-tier suffixes that persisted model disclosures may carry, including lineage entries.
fn strip_model_tiers(model: &str) -> String {
    let mut display = model.to_string();
    while let Some(start) = display.find(" (tier ") {
        let Some(end) = display[start..].find(')') else {
            break;
        };
        display.replace_range(start..start + end + 1, "");
    }
    display
}

/// The one AI disclosure in the body.
fn render_ai_disclosure(ai: &AgentTaskReviewAiAssistance) -> String {
    let contribution = if ai.contribution.trim().is_empty() {
        "Implementation and reviewer documentation were written by the AI".to_string()
    } else {
        prose(ai.contribution.trim().trim_end_matches('.'))
    };
    let cook_time = ai
        .cook_seconds
        .map(|seconds| {
            format!(
                " Cook time: {}.",
                crate::agent_task_service::cook_activity::format_duration(seconds)
            )
        })
        .unwrap_or_default();
    format!(
        "## AI disclosure\nTool: Homeboy Cook. Agent: {}. Model: {}.{cook_time}\n\n{contribution}, under the direction of the Cook requester. Homeboy reports controller verification separately from this account of the AI's work. A human reviews before merge.",
        prose(&homeboy_tool_disclosure(&ai.tool)),
        prose(&strip_model_tiers(&ai.model))
    )
}

/// Bound retained output so several gates fit in a GitHub PR body. Output
/// containing operator-only references is omitted rather than leaking secrets.
pub(crate) fn published_gate_output(stdout: &str, stderr: &str) -> String {
    let output = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let output = plain_text(&output);
    // Homeboy cannot tell a public link from a private one, so output that
    // carries links stays in run evidence (#17881).
    if contains_operator_only_reference(&output) || output.contains("://") {
        return String::new();
    }
    const MAX_CHARS: usize = 2000;
    let count = output.chars().count();
    if count > MAX_CHARS {
        let tail: String = output.chars().skip(count - MAX_CHARS).collect();
        format!("[output truncated; retained tail]\n{tail}")
    } else {
        output
    }
}

/// Terminal output without ANSI escape sequences or other control characters.
pub(crate) fn plain_text(output: &str) -> String {
    let mut plain = String::with_capacity(output.len());
    let mut chars = output.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // CSI sequences end at a byte in `@`..=`~`; other escapes are two chars.
            if chars.next_if_eq(&'[').is_some() {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if ch == '\n' || ch == '\t' || !ch.is_control() {
            plain.push(ch);
        }
    }
    plain
}

/// Upper bound on the reviewer-facing rendering of a gate program.
const GATE_COMMAND_SUMMARY_MAX_CHARS: usize = 120;

/// The script inside a `bash -c '…'` / `sh -c "…"` wrapper, or the program
/// itself when it is not wrapped.
fn unwrap_shell_wrapper(program: &str) -> &str {
    let wrapper = Regex::new(
        r#"^\s*(?:(?:/usr)?/bin/)?(?:env\s+)?(?:ba|da|z)?sh(?:\s+(?:-[A-Za-z]+|pipefail))*?\s+-[A-Za-z]*c\s+(['"])"#,
    )
    .expect("valid shell wrapper regex");
    let Some(captures) = wrapper.captures(program) else {
        return program;
    };
    let quote = &captures[1];
    let inner = &program[captures.get(0).expect("whole match").end()..];
    let trimmed = inner.trim_end();
    trimmed.strip_suffix(quote).unwrap_or(trimmed)
}

/// Commands a reviewer cares about: the wrapper, blank lines, comments,
/// shebangs and shell option lines (`set -e`) are dropped.
pub(crate) fn meaningful_gate_commands(program: &str) -> Vec<&str> {
    unwrap_shell_wrapper(program)
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && *line != "set"
                && !line.starts_with("set ")
                && !matches!(*line, "'" | "\"")
        })
        .collect()
}

/// Single-line, bounded rendering of a gate program's meaningful commands.
fn gate_command_summary(program: &str) -> Option<String> {
    let commands = meaningful_gate_commands(program);
    if commands.is_empty() {
        return None;
    }
    Some(bounded_gate_name(&commands.join("; ")))
}

/// A reviewer-facing gate name bounded to [`GATE_COMMAND_SUMMARY_MAX_CHARS`],
/// ending in an ellipsis when cut, so no gate renders a whole script.
pub(crate) fn bounded_gate_name(name: &str) -> String {
    if name.chars().count() <= GATE_COMMAND_SUMMARY_MAX_CHARS {
        return name.to_string();
    }
    let truncated: String = name
        .chars()
        .take(GATE_COMMAND_SUMMARY_MAX_CHARS - 1)
        .collect();
    format!("{}…", truncated.trim_end())
}

/// One plain verdict for the candidate, then one line per gate (command,
/// pass/fail/inherited, duration), CI, and one collapsed provenance block.
fn render_verification(dossier: &AgentTaskReviewDossier) -> Option<String> {
    let mut visible = Vec::new();
    if !dossier.changed_public_contracts.is_empty() {
        visible.push(render_public_contract_evidence(dossier));
    }
    let base = dossier
        .verified_base
        .as_ref()
        .map(|base| {
            if let (Some(tip), Some(base_move)) = (&base.publication_sha, base.base_move) {
                return format!(
                    "Base `{}`@`{}` {}.",
                    code(&base.branch),
                    reviewer_commit(&base.sha),
                    crate::agent_task_finalization::reverification_label(
                        base_move,
                        &format!("`{}`", reviewer_commit(tip)),
                    ),
                );
            }
            let advanced = match base.publication_sha.as_deref() {
                Some(observed) if observed != base.sha => match base.behind_by {
                    Some(count) => format!(
                        " advanced to `{}` (base_behind_by: {count})",
                        reviewer_commit(observed)
                    ),
                    None => format!(" advanced to `{}`", reviewer_commit(observed)),
                },
                Some(_) => " unchanged".to_string(),
                None => " (publication state not recorded)".to_string(),
            };
            format!(
                "Base `{}`@`{}`{advanced}.",
                code(&base.branch),
                reviewer_commit(&base.sha)
            )
        })
        .unwrap_or_default();
    let mut output_blocks = Vec::new();
    let mut gate_lines = dossier
        .verified_commands
        .iter()
        .enumerate()
        .map(|(position, command)| {
            let counts = match (command.passed, command.total) {
                (Some(passed), Some(total)) => format!(" ({passed}/{total})"),
                _ => String::new(),
            };
            let verdict = match command.status.as_str() {
                "succeeded" | "passed" => passed_gate_verdict(command.test_execution_outcome),
                other => prose(other),
            };
            // Cook has no external artifact publisher. Publish visible output
            // in the PR body itself, so Lab and local gates have an openable
            // evidence target rather than a controller-local gate id.
            let output = published_gate_output(&command.output, "");
            let evidence = if is_reviewer_url(&command.evidence_ref) {
                format!("[retained gate evidence]({})", command.evidence_ref)
            } else if !output.is_empty() {
                let anchor = format!("cook-gate-output-{}", position + 1);
                let escaped = output
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                output_blocks.push(format!(
                    "<a id=\"{anchor}\"></a>\n<details><summary>Gate {} output</summary>\n\n<pre>{escaped}</pre>\n\n</details>",
                    position + 1
                ));
                format!("[retained gate evidence](#{anchor})")
            } else {
                "[retained gate metadata](#cook-run)".to_string()
            };
            format!(
                "- {}: {verdict}{counts}, {}; {evidence}.",
                gate_name(command.label.as_deref(), &command.command),
                gate_duration(command.elapsed_ms)
            )
        })
        .collect::<Vec<_>>();
    gate_lines.extend(
        dossier
            .inherited_failures
            .iter()
            .map(|failure| render_inherited_failure(dossier, failure)),
    );
    gate_lines.extend(dossier.failed_gates.iter().map(|gate| {
        let tail = gate
            .output_tail
            .lines()
            .map(|line| format!("      {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let line = format!(
            "- {}: failed, {}.",
            gate_name(gate.label.as_deref(), &gate.command),
            gate_duration(gate.elapsed_ms)
        );
        if tail.is_empty() {
            line
        } else {
            format!("{line}\n\n{tail}")
        }
    }));
    let repro = dossier
        .repro
        .map(|repro| format!("{}\n", repro.reviewer_line()))
        .unwrap_or_default();
    let verdict = [candidate_verdict(dossier), base]
        .into_iter()
        .filter(|sentence| !sentence.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !verdict.is_empty() {
        visible.push(verdict);
    }
    if !gate_lines.is_empty() {
        // The CI entry continues the gate entries with no blank line so the
        // whole Verification section renders as one list. (#16316)
        visible.push(format!("{}\n{repro}- CI: pending", gate_lines.join("\n")));
    } else {
        visible.push(format!("{repro}- CI: pending"));
    }
    visible.extend(output_blocks);
    visible.extend(render_cook_run(dossier));
    (!visible.is_empty()).then(|| visible.join("\n\n"))
}

/// The one plain verdict for the published candidate across all its gates.
/// Empty when no gate ran.
fn candidate_verdict(dossier: &AgentTaskReviewDossier) -> String {
    let on_candidate = dossier
        .verified_commands
        .first()
        .map(|command| format!(" on `{}`", reviewer_commit(&command.candidate_commit)))
        .unwrap_or_default();
    let commands = |names: Vec<String>| match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    if !dossier.failed_gates.is_empty() {
        let failed = dossier
            .failed_gates
            .iter()
            .map(|gate| gate_name(gate.label.as_deref(), &gate.command))
            .collect::<Vec<_>>();
        let verb = if failed.len() == 1 { "fails" } else { "fail" };
        return format!("Failed{on_candidate}: {} {verb}.", commands(failed));
    }
    if !dossier.inherited_failures.is_empty() {
        let inherited = dossier
            .inherited_failures
            .iter()
            .map(|failure| gate_name(failure.label.as_deref(), &failure.command))
            .collect::<Vec<_>>();
        let verb = if inherited.len() == 1 {
            "fails"
        } else {
            "fail"
        };
        return format!(
            "Passed{on_candidate}; {} {verb} identically on base.",
            commands(inherited)
        );
    }
    if dossier.verified_commands.is_empty() {
        return String::new();
    }
    format!("All gates passed{on_candidate}.")
}

/// The reviewer-facing gate name: the gate's recorded label, else its
/// meaningful commands, never a materialized input-file name.
fn gate_name(label: Option<&str>, program: &str) -> String {
    let summary = label
        .map(bounded_gate_name)
        .or_else(|| gate_command_summary(program))
        .map(|summary| code(&summary))
        .filter(|summary| !summary.is_empty())
        .unwrap_or_else(|| "gate".to_string());
    format!("`{summary}`")
}

fn gate_duration(elapsed_ms: Option<u128>) -> String {
    elapsed_ms
        .map(|ms| format!("{ms} ms"))
        .unwrap_or_else(|| "duration not recorded".to_string())
}

/// A successful gate passes. Only a reported non-pass test outcome qualifies
/// it; an unconfirmed outcome stays in run evidence, not the PR body.
fn passed_gate_verdict(
    outcome: Option<homeboy_engine_primitives::test_execution::TestExecutionOutcome>,
) -> String {
    use homeboy_engine_primitives::test_execution::TestExecutionOutcome::*;
    match outcome {
        Some(Failed) => "passed; tests reported failures",
        Some(Skipped) => "passed; tests skipped",
        Some(Deferred) => "passed; tests deferred",
        Some(TimedOut) => "passed; tests timed out",
        Some(Cancelled) => "passed; tests cancelled",
        Some(Passed | Unknown) | None => "passed",
    }
    .to_string()
}

const INHERITED_FAILURE_TEST_LIMIT: usize = 10;

/// One Verification entry for a gate whose failure the base reproduces: the
/// gate, the base, and the shared failing tests (capped).
fn render_inherited_failure(
    dossier: &AgentTaskReviewDossier,
    failure: &AgentTaskReviewInheritedFailure,
) -> String {
    let base_sha = reviewer_commit(&failure.base_sha);
    let base = match dossier
        .verified_base
        .as_ref()
        .filter(|base| !failure.base_sha.is_empty() && base.sha == failure.base_sha)
    {
        Some(base) => format!("`{}`@`{base_sha}`", code(&base.branch)),
        None if base_sha.is_empty() => "the recorded base".to_string(),
        None => format!("`{base_sha}`"),
    };
    let summary = match failure.failing_tests.len() {
        0 => format!("the same failure reproduces on base {base}"),
        1 => format!("1 test also fails on base {base}"),
        count => format!("{count} tests also fail on base {base}"),
    };
    let mut lines = vec![format!(
        "- {}: inherited, {}; {summary}.",
        gate_name(failure.label.as_deref(), &failure.command),
        gate_duration(failure.elapsed_ms)
    )];
    lines.extend(
        failure
            .failing_tests
            .iter()
            .take(INHERITED_FAILURE_TEST_LIMIT)
            .map(|test| format!("  - `{}`", code(test))),
    );
    if failure.failing_tests.len() > INHERITED_FAILURE_TEST_LIMIT {
        lines.push(format!(
            "  - …and {} more",
            failure.failing_tests.len() - INHERITED_FAILURE_TEST_LIMIT
        ));
    }
    lines.join("\n")
}

fn render_cook_run(dossier: &AgentTaskReviewDossier) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(run) = &dossier.cook_run {
        // These identifiers are the purpose of this section (mapping a PR back
        // to its Cook), so they bypass the internal-run-id redaction. They are
        // published only when they are plain identifiers.
        for (label, id) in [
            ("Cook ID", &run.cook_id),
            ("Attempt run ID", &run.attempt_run_id),
        ] {
            if !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                lines.push(format!("- {label}: `{id}`"));
            }
        }
    }
    // Match the visible gate numbers, not internal positional IDs (#16316).
    lines.extend(
        dossier
            .verified_commands
            .iter()
            .enumerate()
            .map(|(position, command)| {
                let counts = match (command.failed, command.ignored) {
                    (Some(failed), Some(ignored)) => {
                        format!("; {failed} failed, {ignored} ignored")
                    }
                    _ => String::new(),
                };
                format!(
                    "- Gate {}: tree `{}`{counts}",
                    position + 1,
                    code(&command.candidate_tree),
                )
            }),
    );
    (!lines.is_empty()).then(|| {
        format!(
            "<a id=\"cook-run\"></a>\n<details><summary>Cook run</summary>\n\n{}\n\n</details>",
            lines.join("\n")
        )
    })
}

/// A gate command as a runnable shell block. Newlines are preserved; local
/// paths and other operator-only references are redacted in place.
fn render_command(command: &str) -> String {
    if command.contains('\n') {
        format!("\n\n{}\n\n", fenced_command(command))
    } else {
        format!("`{}`", code(command))
    }
}

fn fenced_command(command: &str) -> String {
    let command = reviewer_text(&redact_inline_environment_paths(command));
    let command = command.trim_end_matches(['\n', '\r']);
    let longest_backtick_run = command
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_backtick_run.max(2) + 1);
    format!("{fence}sh\n{command}\n{fence}")
}

/// Abbreviate a full git object id; anything else is shown as recorded.
fn reviewer_commit(value: &str) -> String {
    let safe = code(value);
    if safe.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        short_sha(&safe).to_owned()
    } else {
        safe
    }
}

fn render_public_contract_evidence(dossier: &AgentTaskReviewDossier) -> String {
    let contracts = dossier
        .changed_public_contracts
        .iter()
        .map(|contract| format!("- `{}`: {}", code(&contract.id), prose(&contract.summary)))
        .collect::<Vec<_>>()
        .join("\n");
    let evidence = dossier
        .public_contract_evidence
        .as_ref()
        .expect("validated before rendering");
    let status = match &evidence.external_usage.status {
        AgentTaskExternalUsageStatus::Completed => "completed",
        AgentTaskExternalUsageStatus::UnavailableManualReview => "unavailable_manual_review",
    };
    format!(
        "**Declared public contracts**\n{contracts}\n\n**Compatibility impact:** {}\n\n**External-consumer impact:** {}\n\n**External usage:** {status}; source: {}; limitations: {}; evidence: {}",
        prose(&evidence.compatibility_impact),
        prose(&evidence.external_consumer_impact),
        prose(&evidence.external_usage.source),
        prose(&evidence.external_usage.limitations),
        evidence.external_usage.url,
    )
}
fn render_evidence(evidence: &[AgentTaskReviewEvidence]) -> String {
    evidence
        .iter()
        .filter(|item| !contains_operator_only_reference(&item.summary))
        .map(|item| match &item.url {
            Some(url) => format!("- {}: {url}", prose(&item.summary)),
            None => format!("- {}", prose(&item.summary)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ordered_sections(profile: &AgentTaskReviewProfile) -> Vec<AgentTaskReviewSectionId> {
    let mut sections = profile.section_order.clone();
    for id in [
        AgentTaskReviewSectionId::Summary,
        AgentTaskReviewSectionId::WhatChanged,
        AgentTaskReviewSectionId::Verification,
        AgentTaskReviewSectionId::SourceRelationships,
    ] {
        if !sections.contains(&id) {
            sections.push(id);
        }
    }
    sections
}
fn required(profile: &AgentTaskReviewProfile, id: AgentTaskReviewSectionId) -> bool {
    profile.required_sections.contains(&id)
}
fn scalar(field: &str, value: &str) -> Result<()> {
    let offending = value
        .find(|character: char| character.is_control())
        .or_else(|| value.find("<!--"))
        .or_else(|| value.find("</"));
    if let Some(start) = offending {
        let excerpt: String = value[start..].chars().take(24).collect();
        return invalid(
            field,
            &format!(
                "scalar content cannot contain control, newline, or closing markup (at {excerpt:?})"
            ),
        );
    }
    Ok(())
}

/// Agent prose is passed through as markdown, so inline code, emphasis and
/// links render. Only the protections that matter for a PR body remain: HTML
/// comments are removed, raw HTML outside code spans is neutralized, and no
/// line may open a heading that could forge a section of the body.
fn prose(value: &str) -> String {
    if contains_operator_only_reference(value) {
        return String::new();
    }
    neutralize_raw_html(&strip_html_comments(value))
        .lines()
        .map(|line| {
            let content = line.trim_start();
            if content.starts_with('#') {
                format!("\\{content}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_html_comments(value: &str) -> String {
    let mut rendered = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("<!--") {
        rendered.push_str(&rest[..start]);
        rest = match rest[start + 4..].find("-->") {
            Some(end) => &rest[start + 4 + end + 3..],
            None => "",
        };
    }
    rendered.push_str(rest);
    rendered
}

/// Escape the `<` of anything outside a code span that GitHub would treat as
/// raw HTML (a tag, closing tag, declaration or processing instruction).
/// Autolinks such as `<https://example.com>` are left intact.
fn neutralize_raw_html(value: &str) -> String {
    let characters = value.chars().collect::<Vec<_>>();
    let mut rendered = String::with_capacity(value.len());
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if character == '`' {
            let run = characters[index..]
                .iter()
                .take_while(|&&c| c == '`')
                .count();
            let fence = "`".repeat(run);
            let remainder: String = characters[index + run..].iter().collect();
            if let Some(close) = find_closing_backticks(&remainder, run) {
                let span: String = characters[index + run..index + run + close]
                    .iter()
                    .collect();
                rendered.push_str(&fence);
                rendered.push_str(&span);
                rendered.push_str(&fence);
                index += run + close + run;
            } else {
                rendered.push_str(&fence);
                index += run;
            }
            continue;
        }
        if character == '<' {
            let next = characters.get(index + 1).copied();
            let autolink = {
                let tail: String = characters[index + 1..]
                    .iter()
                    .take_while(|&&c| c != '>')
                    .collect();
                tail.contains("://") && !tail.contains(char::is_whitespace)
            };
            if !autolink
                && next.is_some_and(|next| {
                    next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?')
                })
            {
                rendered.push_str("&lt;");
                index += 1;
                continue;
            }
        }
        rendered.push(character);
        index += 1;
    }
    rendered
}

/// Character offset of a backtick run of exactly `run` length in `value`.
fn find_closing_backticks(value: &str, run: usize) -> Option<usize> {
    let characters = value.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '`' {
            let length = characters[index..]
                .iter()
                .take_while(|&&c| c == '`')
                .count();
            if length == run {
                return Some(index);
            }
            index += length;
        } else {
            index += 1;
        }
    }
    None
}

fn code(value: &str) -> String {
    reviewer_text(value).replace('`', "'")
}

/// Omit an unsafe value rather than publishing a redaction placeholder.
fn reviewer_text(value: &str) -> String {
    if contains_operator_only_reference(value) {
        String::new()
    } else {
        value.to_string()
    }
}

pub fn reviewer_runnable_command(value: &str) -> bool {
    reviewer_safe_command(value).is_some()
}

/// Build a reviewer command from durable gate source without exposing local
/// absolute paths. Inline environment values become references to the same
/// variable, which reviewers can set for their own environment.
pub fn reviewer_safe_command(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        return None;
    }
    let command = redact_inline_environment_paths(value);
    command_unsafe_tokens(&command)
        .is_empty()
        .then_some(command)
}

/// A token that keeps a gate from producing a reviewer-safe command, and the
/// reviewer-safety rule it violates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerUnsafeToken {
    pub token: String,
    pub rule: &'static str,
}

/// Every distinct token, in source order, that keeps `value` from producing a
/// reviewer-safe command. Empty exactly when [`reviewer_safe_command`] accepts
/// a non-empty `value`; both derive from one rule set.
pub fn reviewer_unsafe_tokens(value: &str) -> Vec<ReviewerUnsafeToken> {
    let command = redact_inline_environment_paths(value);
    let mut tokens: Vec<ReviewerUnsafeToken> = Vec::new();
    for (token, rule) in command_unsafe_tokens(&command) {
        if !tokens.iter().any(|known| known.token == token) {
            tokens.push(ReviewerUnsafeToken { token, rule });
        }
    }
    tokens
}

/// Operator-only tokens of a shell command. Heredoc bodies are stdin data in
/// another program's syntax (#18515): a `//` comment, a `/regex/` literal or a
/// root-relative fixture href there is not a path the reviewer's shell opens.
/// Bodies are still published, so they keep the rules that protect operator
/// secrets and identity: credentials and home-directory paths.
fn command_unsafe_tokens(command: &str) -> Vec<(String, &'static str)> {
    let (shell, bodies) = crate::shell_heredoc::split_heredocs(command);
    let mut tokens: Vec<(String, &'static str)> = operator_only_tokens(&shell)
        .map(|(token, rule)| (token.to_string(), rule))
        .collect();
    for body in bodies {
        tokens.extend(
            operator_only_tokens(body)
                .filter(|(token, rule)| {
                    *rule == RULE_CREDENTIAL
                        || (*rule == RULE_LOCAL_PATH && home_directory_path(token))
                })
                .map(|(token, rule)| (token.to_string(), rule)),
        );
    }
    tokens
}

fn home_directory_path(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.contains("/users/") || lower.contains("/home/") || lower.contains("~/")
}

/// Inline `NAME=/absolute/path` assignments become `NAME="${NAME}"`, which a
/// reviewer can set for their own environment.
fn redact_inline_environment_paths(value: &str) -> String {
    Regex::new(r"\S+")
        .expect("valid word regex")
        .replace_all(value, |captures: &regex::Captures<'_>| {
            let token = &captures[0];
            let Some((name, assigned)) = token.split_once('=') else {
                return token.to_string();
            };
            if name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase() || ch == '_')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
                && machine_local_gate_path(normalize_reviewer_token(assigned))
            {
                format!("{name}=\"${{{name}}}\"")
            } else {
                token.to_string()
            }
        })
        .into_owned()
}

fn contains_operator_only_reference(value: &str) -> bool {
    operator_only_tokens(value).next().is_some()
}

/// Whitespace-separated words of `value` that are operator-only, paired with
/// the rule each one violates. This is the single reviewer-safety rule set.
fn operator_only_tokens(value: &str) -> impl Iterator<Item = (&str, &'static str)> {
    value.split_whitespace().filter_map(|word| {
        let operand = word.trim_start_matches(|ch: char| ch.is_ascii_digit());
        let operand = if operand.starts_with(['<', '>']) {
            operand.trim_start_matches(['<', '>'])
        } else {
            word
        };
        let normalized = normalize_reviewer_token(operand);
        if reviewer_credential_flag(normalized) {
            Some((word, RULE_CREDENTIAL))
        } else {
            operator_only_reference_rule(normalized).map(|rule| (word, rule))
        }
    })
}

const RULE_CREDENTIAL: &str = "credential-bearing argument";
const RULE_LOCAL_HOST: &str = "machine-local hostname";
const RULE_LOCAL_PATH: &str = "machine-local absolute path";
const RULE_OPERATOR_URI: &str = "operator-only URI scheme";
const RULE_RUN_ID: &str = "internal run identifier";
const RULE_URL: &str = "URL must be public HTTPS without credentials, query, or local/IP host";

fn normalize_reviewer_token(value: &str) -> &str {
    let punctuation = |ch| matches!(ch, '(' | ')' | '[' | ']' | ',' | ':' | ';' | '\'' | '"');
    value
        .trim_start_matches(punctuation)
        .trim_end_matches(|ch| ch == '.' || punctuation(ch))
}

fn reviewer_credential_flag(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "--token"
            | "--api-key"
            | "--api_key"
            | "--apikey"
            | "--secret"
            | "--password"
            | "--authorization"
            | "--auth-token"
            | "--access-token"
            | "--github-token"
    )
}

fn operator_only_reference(value: &str) -> bool {
    operator_only_reference_rule(value).is_some()
}

fn operator_only_reference_rule(value: &str) -> Option<&'static str> {
    let lower = value.to_ascii_lowercase();
    if let Some((name, assigned_value)) = value.split_once('=') {
        let name = name
            .trim_start_matches('-')
            .to_ascii_lowercase()
            .replace('-', "_");
        if [
            "token",
            "secret",
            "password",
            "apikey",
            "api_key",
            "authorization",
            "auth_token",
            "access_token",
            "github_token",
        ]
        .contains(&name.as_str())
        {
            return Some(RULE_CREDENTIAL);
        }
        if let Some(rule) = operator_only_reference_rule(normalize_reviewer_token(assigned_value)) {
            return Some(rule);
        }
    }
    if lower.contains("localhost") {
        return Some(RULE_LOCAL_HOST);
    }
    if lower.starts_with("runner-artifact://")
        || lower.starts_with("artifact://")
        || lower.starts_with("homeboy://")
        || lower.starts_with("file://")
    {
        return Some(RULE_OPERATOR_URI);
    }
    if machine_local_gate_path(value) {
        return Some(RULE_LOCAL_PATH);
    }
    if value.starts_with("../") {
        return Some("path escapes the repository root");
    }
    if [
        "token=",
        "secret=",
        "password=",
        "apikey=",
        "api_key=",
        "authorization=",
    ]
    .iter()
    .any(|secret| lower.contains(secret))
    {
        return Some(RULE_CREDENTIAL);
    }
    if is_internal_run_id(value) {
        return Some(RULE_RUN_ID);
    }
    // `Url::parse` accepts colon-bearing CLI arguments as custom URI schemes.
    // Only hierarchical references are intended to be URLs in reviewer commands.
    if !value.contains("://") {
        return None;
    }
    let url = reqwest::Url::parse(value).ok()?;
    let host = url.host_str().unwrap_or_default();
    (url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".test")
        || host_ip_literal(host).is_some())
    .then_some(RULE_URL)
}

fn machine_local_gate_path(value: &str) -> bool {
    use std::path::Path;

    if value.starts_with("~/") {
        return true;
    }
    let path = Path::new(value);
    path.is_absolute()
        && !portable_device_path(value)
        && ([
            "/Users",
            "/home",
            "/root",
            "/tmp",
            "/var/tmp",
            "/private",
            "/var/folders",
        ]
        .iter()
        .any(|root| path.starts_with(root))
            || homeboy_core::paths::homeboy_data()
                .is_ok_and(|root| path.starts_with(root.join("controller-scratch")))
            || std::env::current_dir()
                .is_ok_and(|root| root.parent().is_some() && path.starts_with(root))
            || path.exists())
}

/// Device paths every supported runner provides, so a gate naming one (as a
/// word or a redirect target) is portable rather than machine-local (#20235).
fn portable_device_path(value: &str) -> bool {
    matches!(
        value,
        "/dev/null" | "/dev/stdin" | "/dev/stdout" | "/dev/stderr"
    ) || value
        .strip_prefix("/dev/fd/")
        .is_some_and(|fd| !fd.is_empty() && fd.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_internal_run_id(value: &str) -> bool {
    ["agent-task-", "cook-", "run-"].iter().any(|prefix| {
        value.starts_with(prefix)
            && value.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
            && value.chars().any(|character| character.is_ascii_digit())
    })
}
fn relationship_reference(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("https://github.com/") {
        if let Some((repository, number)) = rest.split_once("/issues/") {
            return format!("{repository}#{number}");
        }
    }
    value.to_string()
}
fn bullets(values: &[String]) -> String {
    values
        .iter()
        .map(|value| prose(value))
        .filter(|value| !value.trim().is_empty())
        .map(|value| format!("- {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}
fn unique_sections(field: &str, values: &[AgentTaskReviewSectionId]) -> Result<()> {
    let mut unique = std::collections::BTreeSet::new();
    if values.iter().any(|value| !unique.insert(value)) {
        return invalid(field, "section identifiers must be unique");
    }
    Ok(())
}
fn builtin_section_name(id: &str) -> bool {
    matches!(
        id,
        "summary" | "what_changed" | "verification" | "source_relationships"
    )
}
fn issue_pattern() -> Regex {
    Regex::new(r"^(?:#\d+|[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+#\d+|https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/issues/\d+)$").expect("valid issue regex")
}
pub fn validate_issue_reference(value: &str) -> Result<()> {
    if issue_pattern().is_match(value) {
        Ok(())
    } else {
        invalid(
            "source_relationships.reference",
            "issue references must be #number, owner/repo#number, or a github.com issue URL",
        )
    }
}
/// `Closes` and `Refs` must name a GitHub issue so GitHub links it.
/// `Relates to` additionally accepts a public HTTPS reference, such as a task
/// tracked outside GitHub, rendered verbatim as a single-line link.
pub fn validate_issue_relationship(relationship: &AgentTaskReviewIssueRelationship) -> Result<()> {
    let reference = relationship.reference.as_str();
    if relationship.kind == AgentTaskReviewIssueRelationshipKind::RelatesTo
        && !issue_pattern().is_match(reference)
    {
        if reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return invalid(
                "source_relationships.reference",
                "relationship references must be a single token",
            );
        }
        return validate_reviewer_url(
            "source_relationships.reference",
            reference,
            "source_relationships",
        );
    }
    validate_issue_reference(reference)
}

/// Map a task source ref onto the PR's source relationship.
///
/// A GitHub issue in the PR's destination repository (same host, owner and
/// repository, compared case-insensitively) becomes `Closes #n`. Any other
/// HTTPS task URL becomes `Relates to`: an issue or PR in another repository
/// on the destination's host as `owner/repo#n`, a same-repository PR as `#n`,
/// and anything else (another host, a non-GitHub tracker) as the URL itself.
/// Non-HTTPS refs (prompts, Homeboy run refs) and references that would not
/// pass dossier validation yield `None`.
pub fn task_issue_relationship(
    source_ref: &str,
    destination: Option<&homeboy_core::git::release_download::GitHubRepo>,
) -> Option<AgentTaskReviewIssueRelationship> {
    let source_ref = source_ref.trim();
    if !is_reviewer_url(source_ref) {
        return None;
    }
    // `Url` normalizes the host to lowercase before the GitHub parser checks it.
    let url = reqwest::Url::parse(source_ref).ok()?;
    let github_item =
        homeboy_core::git::release_download::parse_github_url(url.as_str()).and_then(|repo| {
            let segments = url.path_segments()?.collect::<Vec<_>>();
            match segments.as_slice() {
                [_, _, kind @ ("issues" | "pull"), number, ..]
                    if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    Some((repo, *kind == "issues", number.to_string()))
                }
                _ => None,
            }
        });
    let same_host = |repo: &homeboy_core::git::release_download::GitHubRepo| {
        destination.is_some_and(|dest| dest.host.eq_ignore_ascii_case(&repo.host))
    };
    let (kind, reference) = match github_item {
        Some((repo, is_issue, number)) => {
            let same_repo = destination.is_some_and(|dest| {
                dest.host.eq_ignore_ascii_case(&repo.host)
                    && dest.owner.eq_ignore_ascii_case(&repo.owner)
                    && dest.repo.eq_ignore_ascii_case(&repo.repo)
            });
            if same_repo && is_issue {
                (
                    AgentTaskReviewIssueRelationshipKind::Closes,
                    format!("#{number}"),
                )
            } else if same_repo {
                (
                    AgentTaskReviewIssueRelationshipKind::RelatesTo,
                    format!("#{number}"),
                )
            } else if same_host(&repo) {
                (
                    AgentTaskReviewIssueRelationshipKind::RelatesTo,
                    format!("{}/{}#{number}", repo.owner, repo.repo),
                )
            } else {
                (
                    AgentTaskReviewIssueRelationshipKind::RelatesTo,
                    source_ref.to_string(),
                )
            }
        }
        None => (
            AgentTaskReviewIssueRelationshipKind::RelatesTo,
            source_ref.to_string(),
        ),
    };
    let relationship = AgentTaskReviewIssueRelationship {
        kind,
        reference,
        explicit_close: false,
    };
    validate_issue_relationship(&relationship).ok()?;
    Some(relationship)
}

/// Extract closing directives from the requester's prompt or task
/// instructions. URLs must resolve to issues in the publication repository;
/// bare `#N` is local. Task issue bodies are not scanned here: their prose
/// describes context, not this publication (#20433). See
/// [`marked_task_closures`].
pub(crate) fn explicit_task_closures<'a>(
    instructions: &'a str,
    destination: Option<&'a homeboy_core::git::release_download::GitHubRepo>,
) -> impl Iterator<Item = AgentTaskReviewIssueRelationship> + 'a {
    static CLOSING: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r#"(?i)\b(?:closes|fixes|resolves)\s+[`"'(\[]?(#[0-9]+\b|https://[^\s<>()`"'\[\]]+)"#,
        )
        .expect("valid task closing directive regex")
    });
    CLOSING
        .captures_iter(instructions)
        .filter_map(move |captures| explicit_closure(&captures[1], destination))
}

/// Extract closing directives a task issue body declares with the explicit
/// `Cook-Closes:` marker line, e.g. `Cook-Closes: #7, #8` on an umbrella
/// issue. Free prose in the body never closes anything.
pub(crate) fn marked_task_closures<'a>(
    body: &'a str,
    destination: Option<&'a homeboy_core::git::release_download::GitHubRepo>,
) -> impl Iterator<Item = AgentTaskReviewIssueRelationship> + 'a {
    static MARKER: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?im)^[ \t]*cook-closes:[ \t]*(.+)$").expect("valid closing marker regex")
    });
    MARKER
        .captures_iter(body)
        .flat_map(|captures| {
            captures
                .get(1)
                .map(|targets| targets.as_str())
                .unwrap_or_default()
                .split([',', ' ', '\t'])
                .filter(|target| !target.is_empty())
                .collect::<Vec<_>>()
        })
        .filter_map(move |target| explicit_closure(target, destination))
}

fn explicit_closure(
    target: &str,
    destination: Option<&homeboy_core::git::release_download::GitHubRepo>,
) -> Option<AgentTaskReviewIssueRelationship> {
    let target = target
        .trim_start_matches(['`', '"', '\'', '(', '['])
        .trim_end_matches(['`', '"', '\'', ')', ']', '.', ',', ';', ':']);
    if let Some(digits) = target.strip_prefix('#') {
        return (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| {
            AgentTaskReviewIssueRelationship {
                kind: AgentTaskReviewIssueRelationshipKind::Closes,
                reference: target.to_string(),
                explicit_close: true,
            }
        });
    }
    let mut relationship = task_issue_relationship(target, destination)?;
    (relationship.kind == AgentTaskReviewIssueRelationshipKind::Closes).then(|| {
        relationship.explicit_close = true;
        relationship
    })
}

/// Reconcile source relationships with the PR being updated. Its own source
/// reference is not a relationship; closing references from its body survive
/// unless this publication already decided that reference's relationship, so a
/// task that is no longer proven is not re-closed by its previous body (#18931).
pub fn reconcile_existing_pr_relationships(
    relationships: &mut Vec<AgentTaskReviewIssueRelationship>,
    target_url: &str,
    existing_body: &str,
) {
    let destination = homeboy_core::git::release_download::parse_github_url(target_url);
    if let Some(target) = task_issue_relationship(target_url, destination.as_ref()) {
        relationships.retain(|relationship| {
            relationship.reference != target.reference && relationship.reference != target_url
        });
    }
    let closing = Regex::new(
        r"(?i)\b(?:close[sd]?|fix(?:es|ed)?|resolve[sd]?)\s+(#[0-9]+|[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+#[0-9]+|https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/issues/[0-9]+)\b",
    ).expect("valid closing reference regex");
    for captures in closing.captures_iter(existing_body) {
        let relationship = AgentTaskReviewIssueRelationship {
            kind: AgentTaskReviewIssueRelationshipKind::Closes,
            reference: captures[1].to_string(),
            explicit_close: false,
        };
        if validate_issue_relationship(&relationship).is_ok()
            && !relationships
                .iter()
                .any(|existing| existing.reference == relationship.reference)
        {
            relationships.push(relationship);
        }
    }
}

fn is_reviewer_url(value: &str) -> bool {
    value.starts_with("https://") && !operator_only_reference(value)
}
fn validate_reviewer_url(field: &str, value: &str, provenance: &str) -> Result<()> {
    let url = match reqwest::Url::parse(value) {
        Ok(url) => url,
        Err(_) => return invalid_reviewer_url(field, value, provenance, "is invalid"),
    };
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || operator_only_reference(value)
        || host.is_empty()
        || non_public_reviewer_host(host)
    {
        return invalid_reviewer_url(field, value, provenance, "must be a public HTTPS URL");
    }
    Ok(())
}
/// `Url::host_str` serializes IPv6 literals in bracketed form (`[::1]`), which
/// `IpAddr::from_str` rejects. Strip the brackets so IPv6 hosts are recognised
/// as IP literals instead of being misread as DNS names.
fn host_ip_literal(host: &str) -> Option<std::net::IpAddr> {
    let literal = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    literal.parse::<std::net::IpAddr>().ok()
}
/// Reviewer evidence URLs are shown to reviewers and may be fetched, so a host
/// that only resolves inside the producing machine or network is an SSRF pivot
/// rather than review evidence. `operator_only_reference` already rejects these
/// as a side effect of its broader operator-only policy; stating the SSRF
/// intent explicitly at the security boundary keeps a future relaxation of that
/// policy from silently reopening the hole.
fn non_public_reviewer_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    host_ip_literal(host).is_some_and(is_non_public_ip)
}
/// Loopback, private, link-local, unique-local, and unspecified addresses are
/// never reachable for a reviewer. The IPv4 link-local range covers the cloud
/// metadata endpoint `169.254.169.254`, the classic SSRF target.
fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        std::net::IpAddr::V6(ip) => {
            // `Ipv6Addr::is_unique_local` and `is_unicast_link_local` are still
            // unstable, so match `fc00::/7` and `fe80::/10` by prefix.
            ip.is_loopback()
                || ip.is_unspecified()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| is_non_public_ip(std::net::IpAddr::V4(mapped)))
        }
    }
}
fn invalid_reviewer_url(field: &str, value: &str, provenance: &str, problem: &str) -> Result<()> {
    invalid(
        field,
        &format!("reviewer evidence URL `{value}` from {provenance} {problem}"),
    )
}
fn invalid(field: &str, message: &str) -> Result<()> {
    Err(Error::validation_invalid_argument(
        field, message, None, None,
    ))
}
fn dossier_schema() -> String {
    AGENT_TASK_REVIEW_DOSSIER_SCHEMA.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(
        host: &str,
        owner: &str,
        repo: &str,
    ) -> homeboy_core::git::release_download::GitHubRepo {
        homeboy_core::git::release_download::GitHubRepo {
            host: host.into(),
            owner: owner.into(),
            repo: repo.into(),
        }
    }

    fn relationship(
        kind: AgentTaskReviewIssueRelationshipKind,
        reference: &str,
    ) -> Option<AgentTaskReviewIssueRelationship> {
        Some(AgentTaskReviewIssueRelationship {
            kind,
            reference: reference.into(),
            explicit_close: false,
        })
    }

    /// Only an issue in the destination repository (same host, owner and
    /// repo, compared case-insensitively) closes; pull requests, cross-repo
    /// issues and external trackers relate, and non-URL refs are dropped.
    #[test]
    fn task_issue_relationship_closes_only_destination_repo_issues() {
        use AgentTaskReviewIssueRelationshipKind::{Closes, RelatesTo};
        let github = destination("github.com", "Extra-Chill", "homeboy");
        let enterprise = destination("github.example.com", "Team", "App");
        for (url, dest, expected) in [
            (
                "https://github.com/extra-chill/HOMEBOY/issues/16247",
                Some(&github),
                relationship(Closes, "#16247"),
            ),
            (
                "https://github.com/Extra-Chill/other/issues/7",
                Some(&github),
                relationship(RelatesTo, "Extra-Chill/other#7"),
            ),
            (
                "https://github.com/Extra-Chill/homeboy/pull/9",
                Some(&github),
                relationship(RelatesTo, "#9"),
            ),
            (
                "https://linear.app/team/issue/HB-1",
                Some(&github),
                relationship(RelatesTo, "https://linear.app/team/issue/HB-1"),
            ),
            // Without a known destination nothing can be closed.
            (
                "https://github.com/Extra-Chill/homeboy/issues/3",
                None,
                relationship(RelatesTo, "https://github.com/Extra-Chill/homeboy/issues/3"),
            ),
            ("prompt:do-it", Some(&github), None),
            ("homeboy://agent-task/run/x", Some(&github), None),
            (
                "https://GitHub.example.com/team/app/issues/5",
                Some(&enterprise),
                relationship(Closes, "#5"),
            ),
            (
                "https://github.example.com/team/lib/issues/6",
                Some(&enterprise),
                relationship(RelatesTo, "team/lib#6"),
            ),
            // Same owner/repo on a different host is a different repository.
            (
                "https://github.com/Team/App/issues/5",
                Some(&enterprise),
                relationship(RelatesTo, "https://github.com/Team/App/issues/5"),
            ),
        ] {
            assert_eq!(task_issue_relationship(url, dest), expected, "{url}");
        }
    }

    #[test]
    fn existing_pr_relationships_render_without_self_reference() {
        let dest = destination("github.com", "Extra-Chill", "homeboy");
        let target = "https://github.com/Extra-Chill/homeboy/pull/9";
        for (source, existing_body, expected) in [
            (target, "Original work.\n\nCloses #7", "Closes #7"),
            (
                "https://github.com/Extra-Chill/homeboy/pull/10",
                "",
                "Relates to #10",
            ),
            (
                "https://github.com/Extra-Chill/homeboy/issues/7",
                "",
                "Closes #7",
            ),
        ] {
            let mut value = dossier();
            value.source_relationships = task_issue_relationship(source, Some(&dest))
                .into_iter()
                .collect();
            reconcile_existing_pr_relationships(
                &mut value.source_relationships,
                target,
                existing_body,
            );
            enrich_dossier(&mut value, &[], &[]);
            value.validate(&default_profile()).unwrap();
            let body = render_review_dossier(&value, &default_profile());
            assert!(body.contains(expected), "{body}");
            assert!(!body.contains("Relates to #9"), "{body}");
            assert!(!body.contains(target), "{body}");
        }
    }

    #[test]
    fn task_issue_relationship_survives_validation_and_enrichment() {
        let dest = destination("github.com", "Extra-Chill", "homeboy");
        let mut value = dossier();
        value.source_relationships = [
            "https://github.com/Extra-Chill/homeboy/issues/16247",
            "https://linear.app/team/issue/HB-1",
        ]
        .into_iter()
        .filter_map(|url| task_issue_relationship(url, Some(&dest)))
        .collect();
        enrich_dossier(&mut value, &[], &[]);
        value.validate(&default_profile()).unwrap();
        let body = render_review_dossier(&value, &default_profile());
        assert!(body.contains("Closes #16247"), "{body}");
        assert!(
            body.contains("Relates to https://linear.app/team/issue/HB-1"),
            "{body}"
        );
        // Closes still rejects a non-GitHub reference.
        assert!(
            validate_issue_relationship(&AgentTaskReviewIssueRelationship {
                kind: AgentTaskReviewIssueRelationshipKind::Closes,
                reference: "https://linear.app/team/issue/HB-1".into(),
                explicit_close: false,
            })
            .is_err()
        );
    }

    /// The failure that discarded two fully-verified cooks on 2026-08-13: the
    /// agent answered a prose field with bullets, the parse hard-errored, and
    /// the candidate was thrown away before its gates ran. Both prose shapes
    /// must now parse. (#12386)
    #[test]
    fn prose_fields_accept_a_list_as_well_as_a_string() {
        let outputs = serde_json::json!({
            "review_form": {
                "summary": ["Adds the guard.", "Refs #12386."],
                "pr_title": "fix(agent-task): guard the reload render path",
                "what_changed": ["one", "two"],
                "completion": "complete",
            }
        });

        let form = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect("a list-shaped prose field must not be a hard error")
            .expect("form present");

        assert_eq!(form.summary, "Adds the guard. Refs #12386.");
        assert_eq!(
            form.what_changed,
            vec!["one".to_string(), "two".to_string()]
        );
        form.validate(PrTitlePolicy::ConventionalCommit)
            .expect("a coerced form is still valid");

        // The inverse shape: a single paragraph where a bullet list was asked
        // for. The trailing newline must not become an empty bullet.
        let outputs = serde_json::json!({
            "review_form": {
                "summary": "s",
                "pr_title": "fix(agent-task): guard the reload render path",
                "what_changed": "first line\nsecond line\n",
            }
        });
        let form = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect("a string-shaped list field must not be a hard error")
            .expect("form present");
        assert_eq!(
            form.what_changed,
            vec!["first line".to_string(), "second line".to_string()]
        );
    }

    /// Regression for #15397 / #15051 / #16523: a model that writes
    /// multi-paragraph prose, or prose about markup, must not lose a verified
    /// candidate at promotion, where the dossier refuses newlines, control
    /// characters and closing markup in these fields.
    #[test]
    fn multi_line_prose_is_flattened_so_the_dossier_accepts_it() {
        let outputs = serde_json::json!({
            "review_form": {
                "pr_title": "feat(render-video): add an ability",
                "summary": "Adds a render plan.\n\nAlso adds\tsmoke tests for `<!-- wp:x /-->` and </p>.\r\n",
                "what_changed": ["First line\nwraps here", "  ", "Second"],
                "evidence": [{"summary": "before:\nFAIL x\nafter:\nPASS\t\r\u{0007}</p>"}],
                "completion": "complete",
            }
        });

        let form = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect("multi-line prose parses")
            .expect("form present");

        assert_eq!(
            form.summary,
            "Adds a render plan. Also adds smoke tests for `&lt;!-- wp:x /-->` and &lt;/p>."
        );
        assert_eq!(
            form.what_changed,
            vec!["First line wraps here".to_string(), "Second".to_string()]
        );
        assert_eq!(
            form.evidence[0].summary,
            "before: FAIL x after: PASS &lt;/p>"
        );
        form.validate(PrTitlePolicy::ConventionalCommit)
            .expect("flattened form is valid");
        scalar("summary", &form.summary).expect("flattened prose passes dossier validation");
        for entry in &form.what_changed {
            scalar("what_changed", entry).expect("flattened bullets pass dossier validation");
        }
    }

    /// A shape that still cannot be coerced must say what a valid form needs,
    /// because this error costs the whole cook.
    #[test]
    fn an_uncoercible_shape_reports_what_a_valid_form_requires() {
        let outputs = serde_json::json!({ "review_form": { "summary": 7 } });
        let error = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect_err("a numeric summary is not prose");
        assert!(
            error.to_string().contains("review_form"),
            "message names the field: {error}"
        );
        assert!(
            error.to_string().contains("`summary`"),
            "message states what a valid form requires: {error}"
        );
    }

    /// A prose `completion` reads as absent: the form parses as incomplete and
    /// keeps the rest of the agent's content (#16441).
    #[test]
    fn prose_completion_parses_as_an_incomplete_form() {
        let outputs = serde_json::json!({
            "review_form": {
                "pr_title": "fix(agent-task): guard the reload render path",
                "summary": "Guard the reload path.",
                "what_changed": ["Guard reloads"],
                "compatibility": "Additive",
                "used_for": "Traced the reload path, then implemented and verified the guard.",
                "completion": "All acceptance criteria hold and the gates pass.",
            }
        });

        let form = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect("a prose completion is not a parse error")
            .expect("form present");
        assert_eq!(form.completion, None);
        assert_eq!(
            form.pr_title,
            "fix(agent-task): guard the reload render path"
        );
        assert_eq!(form.summary, "Guard the reload path.");
        assert_eq!(form.what_changed, vec!["Guard reloads".to_string()]);
        let gap = form
            .validate(PrTitlePolicy::ConventionalCommit)
            .expect_err("an absent verdict is incomplete");
        assert!(
            gap.message.contains("completion is missing"),
            "{}",
            gap.message
        );
    }

    fn dossier() -> AgentTaskReviewDossier {
        AgentTaskReviewDossier {
            schema: dossier_schema(),
            summary: "Add dossier".into(),
            what_changed: vec!["Changes output".into()],
            how_to_test: vec![AgentTaskReviewTestStep {
                command: "cargo test dossier".into(),
                expected: "passes".into(),
            }],
            evidence: Vec::new(),
            verified_commands: Vec::new(),
            cook_run: None,
            failed_gates: Vec::new(),
            inherited_failures: Vec::new(),
            changed_public_contracts: Vec::new(),
            public_contract_evidence: None,
            verified_base: None,
            ai_assistance: AgentTaskReviewAiAssistance {
                used: true,
                tool: "Pi".into(),
                model: "openai/gpt-5.6-terra".into(),
                cook_seconds: None,
                contribution: String::new(),
            },
            source_relationships: vec![AgentTaskReviewIssueRelationship {
                kind: AgentTaskReviewIssueRelationshipKind::Closes,
                reference: "#8058".into(),
                explicit_close: false,
            }],
            template_checks: Vec::new(),
            overrides: Vec::new(),
            out_of_scope_changes: Vec::new(),
            self_review: None,
            repro: None,
            delivery: Vec::new(),
            completion: None,
        }
    }

    #[test]
    fn cook_run_names_the_cook_and_attempt_even_without_gates_or_template_section() {
        let worktree = tempfile::tempdir().unwrap();
        let mut value = dossier();
        value.cook_run = Some(AgentTaskReviewCookRun {
            cook_id: "cook-detached-a39a38c2-0c3e-4b70".into(),
            attempt_run_id: "cook-detached-a39a38c2-0c3e-4b70-attempt-2-6fc434e1".into(),
        });
        let profile = default_profile();
        for template in [
            None,
            Some("## Summary\nDescribe the change.\n"),
            Some("## Verification\n"),
        ] {
            if let Some(template) = template {
                std::fs::write(worktree.path().join("PULL_REQUEST_TEMPLATE.md"), template).unwrap();
            }
            let body = render_review_dossier_for_worktree(&value, &profile, worktree.path());
            assert_eq!(
                body.matches("<details><summary>Cook run</summary>").count(),
                1
            );
            assert!(
                body.contains("- Cook ID: `cook-detached-a39a38c2-0c3e-4b70`"),
                "{body}"
            );
            assert!(
                body.contains(
                    "- Attempt run ID: `cook-detached-a39a38c2-0c3e-4b70-attempt-2-6fc434e1`"
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn worktree_template_render_preserves_repository_contract() {
        let worktree = tempfile::tempdir().unwrap();
        let mut value = dossier();
        value.ai_assistance.contribution = "Implemented the rendering change".into();
        let profile = default_profile();
        let original = render_review_dossier(&value, &profile);
        assert_eq!(
            render_review_dossier_for_worktree(&value, &profile, worktree.path()),
            original
        );
        let fixture = include_str!("../tests/fixtures/studio-pr-template.md");
        std::fs::create_dir(worktree.path().join(".github")).unwrap();
        std::fs::write(
            worktree.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
            fixture,
        )
        .unwrap();
        // The higher-precedence GitHub directory wins over docs and root.
        std::fs::create_dir(worktree.path().join("docs")).unwrap();
        std::fs::write(
            worktree.path().join("docs/pull_request_template.md"),
            "wrong docs template",
        )
        .unwrap();
        std::fs::write(
            worktree.path().join("pull_request_template.md"),
            "wrong root template",
        )
        .unwrap();
        let body = render_review_dossier_for_worktree(&value, &profile, worktree.path());
        let headings = |text: &str| {
            text.lines()
                .filter(|line| line.starts_with("## "))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            headings(&body),
            [
                "## Related issues",
                "## How AI was used in this PR",
                "## Proposed Changes",
                "## Testing Instructions",
            ]
        );
        for expected in [
            "Closes #8058",
            "Implemented the rendering change",
            "Pi",
            "openai/gpt-5.6-terra",
            "Add dossier",
            "Changes output",
            "cargo test dossier",
        ] {
            assert!(body.contains(expected), "missing {expected}: {body}");
        }
        for forbidden in [
            "Publication identity:",
            "Measurement evidence is missing:",
            "- [x]",
            "- [ ]",
            "Keep this repository-specific prompt.",
            "wrong docs template",
            "wrong root template",
        ] {
            assert!(!body.contains(forbidden), "unexpected {forbidden}: {body}");
            assert!(!original.contains(forbidden));
        }
        std::fs::rename(
            worktree.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
            worktree.path().join(".github/PuLl_ReQuEsT_tEmPlAtE.Md"),
        )
        .unwrap();
        assert_eq!(
            body,
            render_review_dossier_for_worktree(&value, &profile, worktree.path())
        );
    }

    #[test]
    fn worktree_template_omits_placeholders_and_renders_only_evidenced_checks() {
        let worktree = tempfile::tempdir().unwrap();
        let mut value = dossier();
        value.template_checks = serde_json::from_value(serde_json::json!([
            {"label": "Rendered output", "evidence": "Compared the generated PR body."},
            {"label": "Local CI", "evidence": "  "},
            {"label": "Not in the template", "evidence": "Should not be published."}
        ]))
        .unwrap();
        std::fs::write(
            worktree.path().join("PULL_REQUEST_TEMPLATE.md"),
            "<!-- top-level instructions -->\n\
             ## Summary\n<!-- Describe this change. -->\n- [ ] Updated docs\n\
             ## Empty section\n\n\
             ## How I found it\n<!--\n## Hidden heading\nWrite how you found it.\n-->\n\
             ## Type of change\n- [x] Bug fix\n- [ ] Feature\n\
             ## Tested against\n- [ ] Rendered output\n- [ ] Local CI\n",
        )
        .unwrap();
        let body = render_review_dossier_for_worktree(&value, &default_profile(), worktree.path());
        assert!(body.contains("## Summary\n\nAdd dossier"), "{body}");
        assert!(
            body.contains(
                "## Tested against\n\n- [x] Rendered output — Compared the generated PR body."
            ),
            "{body}"
        );
        for forbidden in [
            "<!--",
            "-->",
            "Hidden heading",
            "Empty section",
            "How I found it",
            "Type of change",
            "Bug fix",
            "Local CI",
            "Should not be published",
            "[ ]",
        ] {
            assert!(!body.contains(forbidden), "unexpected {forbidden}: {body}");
        }
    }

    #[test]
    fn preflight_fields_aggregate_independent_dossier_gaps() {
        let mut value = dossier();
        value.summary.clear();
        value.what_changed.clear();
        value.how_to_test.clear();
        value.ai_assistance.model = "unknown".to_string();

        let error = value
            .validate_preflight_for_publication(&default_profile(), false)
            .expect_err("all supplied dossier gaps are reported together");
        assert!(error.message.contains("3 independent error(s)"));
        let diagnostics = error.details.to_string();
        for field in ["summary", "what_changed", "how_to_test"] {
            assert!(
                diagnostics.contains(field),
                "missing {field}: {diagnostics}"
            );
        }
    }

    fn valid_form() -> AiFilledReviewForm {
        AiFilledReviewForm {
            used_for: String::new(),
            evidence: Vec::new(),
            evidence_required: false,
            template_checks: Vec::new(),
            pr_title: "fix(agent-task): guard the reload render path".into(),
            summary: "Fix the widget so it renders on reload.".into(),
            what_changed: vec!["Guard the null path in render().".into()],
            completion: Some(crate::agent_task_review_dossier::AiReviewCompletion::Complete),
            incomplete_reason: String::new(),
            delivery: Vec::new(),
        }
    }

    #[test]
    fn delivery_accounting_parses_validates_and_renders() {
        let form = AiFilledReviewForm::from_outcome_outputs(&serde_json::json!({
            "review_form": {
                "pr_title": "fix(agent-task): guard the reload render path",
                "summary": "Fix the widget.",
                "what_changed": ["Guard render()."],
                "completion": "complete",
                "delivery": [
                    { "item": "Guard render", "status": "delivered" },
                    { "item": "Cover reload", "status": "not_delivered", "reason": "no fixture" }
                ]
            }
        }))
        .expect("parse")
        .expect("form");
        form.validate(PrTitlePolicy::ConventionalCommit)
            .expect("valid delivery accounting");
        assert_eq!(form.delivery.len(), 2);

        let mut unexplained = form.clone();
        unexplained.delivery[1].reason = None;
        let error = unexplained
            .validate(PrTitlePolicy::ConventionalCommit)
            .expect_err("not_delivered needs a reason");
        assert!(error.message.contains("reason"), "{}", error.message);

        assert!(
            review_form_output_declaration(PrTitlePolicy::Plain).structural_schema["properties"]
                ["delivery"]
                .is_object()
        );

        let mut dossier = dossier();
        assert!(!dossier.has_undelivered_items());
        dossier.delivery = form.delivery;
        assert!(dossier.has_undelivered_items());
        let body = render_review_dossier(&dossier, &AgentTaskReviewProfile::default());
        assert!(
            body.contains(
                "## Delivery\n- Delivered: Guard render\n- Not delivered: Cover reload (no fixture)"
            ),
            "{body}"
        );
    }

    fn promotion(
        command: &str,
        candidate_tree: &str,
    ) -> crate::agent_task_promotion::AgentTaskPromotionReport {
        serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-promotion-report/v1",
            "status": "applied",
            "source": { "kind": "fixture", "task_id": "task" },
            "to_worktree": "fixture",
            "target": { "worktree": "fixture" },
            "candidate": { "base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree" },
            "deterministic_gates": [{
                "id": "gate-connection",
                "visibility": "visible",
                "reveal_policy": "full_evidence",
                "status": "succeeded",
                "command": ["sh", "-c", command],
                "exit_code": 0,
                "stdout": "test result: ok. 175 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.10s",
                "candidate_checkout": {
                    "schema": "homeboy/agent-task-gate-candidate-checkout/v2",
                    "commit": "candidate-commit",
                    "tree": candidate_tree
                }
            }],
            "provenance": {
                "candidate_checkout": {
                    "schema": "homeboy/agent-task-gate-candidate-checkout/v2",
                    "commit": "candidate-commit",
                    "tree": candidate_tree
                }
            },
            "operator_notification": { "status": "completed", "message": "fixture" }
        }))
        .expect("fixture promotion")
    }

    #[test]
    fn completion_is_a_required_structured_verdict() {
        // #16051: completion is declared in the schema, not in prose.
        let declaration = review_form_output_declaration(PrTitlePolicy::ConventionalCommit);
        assert!(declaration.structural_schema["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|field| field == "completion")));

        let mut missing = valid_form();
        missing.completion = None;
        let error = missing
            .validate(PrTitlePolicy::ConventionalCommit)
            .expect_err("completion is required");
        assert!(error.message.contains("completion"), "{}", error.message);

        let mut unexplained = valid_form();
        unexplained.completion = Some(AiReviewCompletion::Incomplete);
        let error = unexplained
            .validate(PrTitlePolicy::ConventionalCommit)
            .expect_err("an incomplete form must say why");
        assert!(
            error.message.contains("incomplete_reason"),
            "{}",
            error.message
        );

        assert!(valid_form().ensure_publishable().is_ok());
    }

    #[test]
    fn incomplete_form_is_valid_but_never_publishable() {
        let value = serde_json::json!({ "review_form": {
            "pr_title": "fix(agent-task): guard reload with null config",
            "summary": "Adds a guard.",
            "what_changed": ["Guard reload"],
            "compatibility": "No behaviour change for valid configs.",
            "used_for": "Traced the crash, then stopped before writing the test.",
            "completion": "incomplete",
            "incomplete_reason": "I could not run the requested regression test."
        }});
        let form = AiFilledReviewForm::from_outcome_outputs(&value)
            .expect("parses")
            .expect("present");
        form.validate(PrTitlePolicy::ConventionalCommit)
            .expect("an honest incomplete form is a valid form");
        assert_eq!(
            form.incomplete_reason(),
            Some("I could not run the requested regression test.")
        );
        let error = form
            .ensure_publishable()
            .expect_err("an incomplete form blocks publication");
        assert!(error.message.contains("not published"), "{}", error.message);
    }

    #[test]
    fn pr_title_rule_follows_component_release_policy() {
        let conventional = homeboy_core::component::Component {
            id: "homeboy".into(),
            changelog_target: Some("docs/changelog.md".into()),
            ..Default::default()
        };
        let plain = homeboy_core::component::Component {
            id: "studio".into(),
            ..Default::default()
        };
        let sentence = "Record what PHP was doing when a site start times out";
        for (component, title, accepted) in [
            (&conventional, sentence, false),
            (
                &conventional,
                "fix(site): record PHP state on timeout",
                true,
            ),
            (&conventional, "", false),
            (&plain, sentence, true),
            (&plain, "", false),
            (&plain, "   ", false),
        ] {
            let policy = PrTitlePolicy::for_component(Some(component));
            let declaration = review_form_output_declaration(policy);
            let schema = &declaration.structural_schema["properties"]["pr_title"];
            assert_eq!(
                schema.get("pattern").is_some(),
                policy == PrTitlePolicy::ConventionalCommit,
                "{}",
                component.id
            );
            assert_eq!(PrTitlePolicy::from_declaration(&declaration), policy);
            let mut form = valid_form();
            form.pr_title = title.to_string();
            assert_eq!(
                form.validate(policy).is_ok(),
                accepted,
                "{} / {title:?}",
                component.id
            );
        }
        assert!(
            review_form_output_declaration(PrTitlePolicy::Plain).structural_schema["properties"]
                ["pr_title"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("plain"))
        );
        assert_eq!(PrTitlePolicy::for_component(None), PrTitlePolicy::Plain);
    }

    #[test]
    fn title_contract_and_actionable_validation() {
        let declaration = review_form_output_declaration(PrTitlePolicy::ConventionalCommit);
        assert!(declaration.structural_schema["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("pr_title")));
        assert_eq!(
            declaration.structural_schema["properties"]["pr_title"]["maxLength"],
            256
        );
        for title in [
            "",
            "TBD",
            "Cook homeboy",
            "two\nlines",
            " padded ",
            &"x".repeat(257),
            "Add serial release mode",
        ] {
            let mut form = valid_form();
            form.pr_title = title.to_string();
            let error = form
                .validate(PrTitlePolicy::ConventionalCommit)
                .expect_err("title must be actionable");
            assert!(error.to_string().contains("review_form.pr_title"));
            assert!(error.to_string().contains("`pr_title`"));
        }
        // The declared pattern is the rule `validate` applies, so the agent
        // reads the same title contract it is held to.
        let pattern = Regex::new(
            declaration.structural_schema["properties"]["pr_title"]["pattern"]
                .as_str()
                .expect("pr_title declares its conventional pattern"),
        )
        .unwrap();
        for title in [
            "fix: keep the segmented front page title",
            "feat(render-video): add an ability",
            "fix(agent-task)!: drop legacy reader",
            "Preserve host-class identity on lowered form carriers",
            "Fix wrapped universal border-box reset detection",
            "wip: half done",
            "feat(): empty scope",
            "fix: ",
        ] {
            let mut form = valid_form();
            form.pr_title = title.to_string();
            assert_eq!(
                pattern.is_match(title),
                form.validate(PrTitlePolicy::ConventionalCommit).is_ok(),
                "{title}"
            );
        }
        let mut missing = serde_json::to_value(valid_form()).unwrap();
        missing.as_object_mut().unwrap().remove("pr_title");
        let parsed =
            AiFilledReviewForm::from_outcome_outputs(&serde_json::json!({"review_form": missing}))
                .unwrap()
                .unwrap();
        assert!(parsed
            .validate(PrTitlePolicy::ConventionalCommit)
            .unwrap_err()
            .to_string()
            .contains("review_form.pr_title"));
    }

    #[test]
    fn renders_candidate_bound_gate_evidence_without_provider_claims() {
        let mut value = dossier();
        value.verified_commands = valid_form()
            .verify_against_promotion(&promotion("cargo test connection", "candidate-tree"))
            .expect("no provider test claim is needed");
        assert_eq!(value.verified_commands[0].evidence_ref, "gate-connection");
        let body = render_review_dossier(&value, &default_profile());
        for expected in [
            "All gates passed on `candidate-commit`.",
            "- `cargo test connection`: passed (175/177), duration not recorded;",
            "<details><summary>Cook run</summary>",
            "- Gate 1: tree `candidate-tree`; 0 failed, 2 ignored",
        ] {
            assert!(body.contains(expected), "missing `{expected}` in {body}");
        }
        // The verified gate is not restated as a reviewer step.
        assert!(!body.contains("Run `cargo test connection`"), "{body}");
    }

    #[test]
    fn accepted_inherited_failure_gate_renders_under_verification_with_tests_and_base() {
        // #19642: a gate that failed and reproduced on the base is listed
        // beside the passing gate, naming the shared failing tests and base.
        let base_sha = "6229120662bb1f753d8e8657c391d4875a31273f";
        let mut proof = promotion("cargo test connection", "candidate-tree");
        let inherited: crate::agent_task_gate::AgentTaskGateReport =
            serde_json::from_value(serde_json::json!({
                "id": "gate-review-test",
                "visibility": "visible",
                "reveal_policy": "full_evidence",
                "status": "accepted_inherited_failure",
                "command": ["sh", "-c", "homeboy review test homeboy"],
                "exit_code": 101,
                "candidate_checkout": {
                    "schema": "homeboy/agent-task-gate-candidate-checkout/v2",
                    "commit": "candidate-commit",
                    "tree": "candidate-tree"
                },
                "baseline_comparison": {
                    "base_ref": base_sha,
                    "exit_code": 101,
                    "failure_fingerprint": "fp",
                    "matches_candidate_failure": true,
                    "result": "baseline_red",
                    "failure_attribution": {
                        "classification": "gate_already_red_on_baseline",
                        "inherited_failures": [
                            "status_purity::status_leaves_every_lifecycle_state_byte_identical",
                            "cook_cargo_gates_skip_fmt_and_reuse_check_without_seeding"
                        ]
                    }
                }
            }))
            .expect("inherited gate fixture");
        proof.deterministic_gates.push(inherited);

        let mut value = dossier();
        value.verified_commands = verified_commands_from_promotion(&proof);
        value.inherited_failures = inherited_failures_from_promotion(&proof);
        value.verified_base = Some(AgentTaskReviewVerifiedBase {
            branch: "main".into(),
            sha: base_sha.into(),
            publication_sha: None,
            behind_by: None,
            base_move: None,
        });
        let body = render_review_dossier(&value, &default_profile());
        let verification = body
            .split("## Verification")
            .nth(1)
            .unwrap_or_else(|| panic!("no Verification section in {body}"));
        for expected in [
            "Passed on `candidate-commit`; `homeboy review test homeboy` fails identically on base. Base `main`@`6229120662bb` (publication state not recorded).",
            "- `cargo test connection`: passed (175/177), duration not recorded;",
            "- `homeboy review test homeboy`: inherited, duration not recorded; 2 tests also fail on base `main`@`6229120662bb`.",
            "  - `status_purity::status_leaves_every_lifecycle_state_byte_identical`",
            "  - `cook_cargo_gates_skip_fmt_and_reuse_check_without_seeding`",
        ] {
            assert!(
                verification.contains(expected),
                "missing `{expected}` in {body}"
            );
        }
    }

    #[test]
    fn different_candidate_fingerprint_is_excluded_from_review_verification() {
        let form = valid_form();
        let mut promotion = promotion("cargo test connection", "candidate-tree");
        promotion.provenance["candidate_checkout"]["tree"] = serde_json::json!("other-tree");
        let verified = form
            .verify_against_promotion(&promotion)
            .expect("optional claims cannot publish a gate from another candidate");
        assert!(verified.is_empty());
    }

    #[test]
    fn exit_zero_command_and_test_execution_are_reported_separately() {
        use crate::agent_task_gate::run_gate_command;

        let workspace = tempfile::tempdir().unwrap();
        let templated = tempfile::tempdir().unwrap();
        std::fs::write(
            templated.path().join("PULL_REQUEST_TEMPLATE.md"),
            "## Summary\n\n## How to test\n\n## AI assistance\n",
        )
        .unwrap();
        let unmapped = tempfile::tempdir().unwrap();
        std::fs::write(
            unmapped.path().join("PULL_REQUEST_TEMPLATE.md"),
            "## Summary\n\n## AI assistance\n",
        )
        .unwrap();
        for (program, structured, expected, label, body_label, counts) in [
            (
                "echo 'WordPress site plan materializer smoke passed.'",
                None,
                None,
                "command succeeded; test execution not confirmed",
                "passed",
                (None, None),
            ),
            (
                "echo 'SKIP: WordPress parser/serializer files are unavailable. Set STATIC_SITE_IMPORTER_WP_ROOT.' >&2",
                None,
                Some("skipped"),
                "command succeeded; test execution reported skipped",
                "passed; tests skipped",
                (None, None),
            ),
            (
                "echo 'Runtime test execution was deferred.'",
                None,
                Some("deferred"),
                "command succeeded; test execution deferred",
                "passed; tests deferred",
                (None, None),
            ),
            (
                "echo 'Unit tests passed.'",
                Some(homeboy_engine_primitives::test_execution::TestExecutionOutcome::Unknown),
                Some("unknown"),
                "command succeeded; test execution not confirmed",
                "passed",
                (None, None),
            ),
            (
                "echo 'test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s'",
                None,
                Some("passed"),
                "tests passed (3/4)",
                "passed (3/4)",
                (Some(3), Some(4)),
            ),
            (
                "echo '[test-results] Total: 4, Passed: 0, Failed: 0, Skipped: 4' >&2",
                None,
                Some("skipped"),
                "command succeeded; test execution reported skipped (0/4)",
                "passed; tests skipped (0/4)",
                (Some(0), Some(4)),
            ),
            (
                "echo 'Dependencies installed'",
                None,
                None,
                "command succeeded; test execution not confirmed",
                "passed",
                (None, None),
            ),
        ] {
            let mut promotion = promotion(program, "candidate-tree");
            let mut report = run_gate_command(workspace.path(), 1, program).unwrap();
            if let Some(outcome) = structured {
                report.test_execution_outcome = Some(outcome);
            }
            report.candidate_checkout = promotion.deterministic_gates[0].candidate_checkout.clone();
            let durable = serde_json::to_value(&report).unwrap();
            assert_eq!(durable["status"], "succeeded", "{program}");
            assert_eq!(durable["test_execution_outcome"], serde_json::json!(expected), "{program}");
            promotion.deterministic_gates = vec![serde_json::from_value(durable).unwrap()];
            promotion.normalize_gate_outcome();
            let gate = &promotion.gate_results[0];
            assert_eq!(gate.status, homeboy_core::gate::HomeboyGateStatus::Passed);
            assert_eq!(gate.evidence["test_execution_outcome"], serde_json::json!(expected));
            assert!(gate.summary.starts_with(label.split(" (").next().unwrap()), "{}", gate.summary);

            let mut dossier = dossier();
            dossier.verified_commands = verified_commands_from_promotion(&promotion);
            let command = &dossier.verified_commands[0];
            assert_eq!((command.passed, command.total), counts, "{program}");
            dossier.how_to_test.push(AgentTaskReviewTestStep {
                command: program.into(),
                expected: "stale expectation".into(),
            });
            for worktree in [workspace.path(), templated.path(), unmapped.path()] {
                let body = render_review_dossier_for_worktree(&dossier, &default_profile(), worktree);
                if matches!(expected, Some("skipped" | "deferred" | "unknown")) {
                    assert!(!promotion.has_visible_passed_gate_for_command(program));
                }
                assert_eq!(
                    body.contains("Some gates skipped or deferred test execution."),
                    matches!(expected, Some("skipped" | "deferred")),
                    "{body}"
                );
                // Unconfirmed test execution stays in run evidence (the gate
                // summary above), not the reviewer body.
                assert!(!body.contains("test execution not confirmed"), "{body}");
                let result = format!("`: {body_label}, ");
                assert_eq!(body.matches(&result).count(), 1, "{body}");
                assert!(!body.contains("stale expectation"), "{body}");
            }
        }
    }

    #[test]
    fn php_style_gate_without_supported_counts_still_derives_verified_command() {
        let form = valid_form();
        let mut promotion = promotion("php artisan test", "candidate-tree");
        promotion.deterministic_gates[0].stdout =
            "PASS  Tests\\Feature\\ExampleTest\nTests: 7 passed".into();
        let verified = form
            .verify_against_promotion(&promotion)
            .expect("unsupported count formats cannot reject a successful gate");
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].command, "php artisan test");
        assert_eq!(verified[0].total, None);
        assert_eq!(verified[0].passed, None);
        assert_eq!(verified[0].failed, None);
        assert_eq!(verified[0].ignored, None);
    }

    #[test]
    fn review_form_rejects_empty_required_fields() {
        for mutate in [
            (|f: &mut AiFilledReviewForm| f.summary.clear()) as fn(&mut AiFilledReviewForm),
            |f| f.what_changed.clear(),
        ] {
            let mut form = valid_form();
            mutate(&mut form);
            assert!(
                form.validate(PrTitlePolicy::ConventionalCommit).is_err(),
                "expected validation failure for cleared required field"
            );
        }
    }

    #[test]
    fn absent_review_form_parses_as_none() {
        assert!(
            AiFilledReviewForm::from_outcome_outputs(&serde_json::json!({}))
                .expect("parse")
                .is_none()
        );
        assert!(AiFilledReviewForm::from_outcome_outputs(
            &serde_json::json!({ "review_form": null })
        )
        .expect("parse")
        .is_none());
    }

    #[test]
    fn gate_evidence_summary_uses_command_bearing_summary_not_positional_id() {
        let gate = HomeboyGateResult::new(
            "gate-1",
            "gate-1",
            homeboy_core::gate::HomeboyGateKind::Command,
            homeboy_core::gate::HomeboyGateStatus::Passed,
        )
        .summary("deterministic gate passed: cargo test widget");
        let label = gate_evidence_summary(&gate);
        assert!(
            label.contains("cargo test widget"),
            "expected the command in the label, got: {label}"
        );
        assert!(
            !label.starts_with("gate-1"),
            "must not lead with the positional id"
        );

        // Without a summary the id is the only label available.
        let bare = HomeboyGateResult::new(
            "gate-2",
            "gate-2",
            homeboy_core::gate::HomeboyGateKind::Command,
            homeboy_core::gate::HomeboyGateStatus::Passed,
        );
        assert_eq!(gate_evidence_summary(&bare), "gate-2: Passed");
    }

    // Gate evidence must fit the dossier's single-line summary field.
    #[test]
    fn gate_evidence_summary_flattens_and_bounds_multi_line_programs() {
        let program = format!(
            "deterministic gate passed: set -e\nfor d in inc tests; do\n  php -l \"$d\" </dev/null <!-- x\ndone\n{}",
            "echo ok; ".repeat(60)
        );
        let gate = HomeboyGateResult::new(
            "gate-3",
            "gate-3",
            homeboy_core::gate::HomeboyGateKind::Command,
            homeboy_core::gate::HomeboyGateStatus::Passed,
        )
        .summary(program);
        let label = gate_evidence_summary(&gate);
        assert!(
            label.starts_with("deterministic gate passed: set -e for d in inc tests; do php -l")
        );
        assert!(label.ends_with("… (Passed)"), "got: {label}");
        assert!(label.chars().count() <= GATE_EVIDENCE_SUMMARY_MAX_CHARS + " (Passed)".len());
        scalar("evidence.summary", &label)
            .expect("gate evidence passes the dossier scalar contract");
    }

    /// Cook PR bodies retain evidence and disclosure without dumping shell programs.
    #[test]
    fn cook_pr_body_pins_the_compact_verification_shape() {
        let gate_command = "set -e\ncargo fmt --all -- --check\nout=$(cargo test --workspace --lib task_issue_relationship 2>&1); echo \"$out\" | grep -E \"^test |test result\" | tail -30\necho \"$out\" | grep -qE \"test result: ok\\. [1-9]\" || { echo \"no task_issue_relationship tests ran\"; exit 1; }\n! echo \"$out\" | grep -q \"FAILED\"\ncargo test -p homeboy-agents --lib agent_task_review_dossier\n";
        let mut value = dossier();
        value.source_relationships = vec![AgentTaskReviewIssueRelationship {
            kind: AgentTaskReviewIssueRelationshipKind::Closes,
            reference: "#16247".into(),
            explicit_close: false,
        }];
        value.summary = "Cook PR bodies now say `Closes #N` when the task URL is an issue in the destination repository, so GitHub closes it on merge.".into();
        value.what_changed = vec![
            "Added `task_issue_relationship` in agent_task_review_dossier.rs, mapping a task URL onto `Closes` or `Relates to`.".into(),
            "Cook finalization fills `source_relationships` from the task's source refs.".into(),
            "Added unit and end-to-end tests for same-repo, cross-repo and external-tracker URLs.".into(),
        ];
        value.how_to_test.clear();
        value.ai_assistance = AgentTaskReviewAiAssistance {
            used: true,
            tool: "Homeboy (pi)".into(),
            model: "anthropic-claude-opus-5-5".into(),
            cook_seconds: None,
            contribution: "Implemented the guard and its regression test.".into(),
        };
        value.evidence.push(AgentTaskReviewEvidence {
            summary: "After fix: 65 tests passed; before fix: repro failed.".into(),
            url: None,
        });
        value.verified_commands = vec![AgentTaskReviewVerifiedCommand {
            label: None,
            elapsed_ms: Some(1234),
            command: gate_command.into(),
            status: "succeeded".into(),
            test_execution_outcome: Some(
                homeboy_engine_primitives::test_execution::TestExecutionOutcome::Passed,
            ),
            candidate_commit: "cf5ddd58adabe779d1c9d26b16d90d83be16805b".into(),
            candidate_tree: "645eaae2998d0612cd2f08c977a31b49c06fec7d".into(),
            evidence_ref: "https://github.com/Extra-Chill/homeboy/actions/runs/123".into(),
            output: String::new(),
            total: Some(65),
            passed: Some(65),
            failed: Some(0),
            ignored: Some(0),
        }];
        value.verified_base = Some(AgentTaskReviewVerifiedBase {
            branch: "main".into(),
            sha: "6229120662bb1f753d8e8657c391d4875a31273f".into(),
            publication_sha: Some("6229120662bb1f753d8e8657c391d4875a31273f".into()),
            behind_by: None,
            base_move: None,
        });
        value
            .validate(&default_profile())
            .expect("valid Cook dossier");

        let body = render_review_dossier(&value, &default_profile());

        for recovered in [false, true] {
            let mut run = value.clone();
            if recovered {
                run.evidence.push(AgentTaskReviewEvidence {
                    summary: "Replacement proof authorized by operator".into(),
                    url: None,
                });
            }
            let rendered = render_review_dossier(&run, &default_profile());
            for fact in [
                "All gates passed on `cf5ddd58adab`. Base `main`@`6229120662bb` unchanged.",
                "- `cargo fmt --all -- --check; out=$(cargo test",
                "…`: passed (65/65), 1234 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/123).",
                "Implemented the guard and its regression test, under the direction of the Cook requester.",
                "1234 ms",
                "[retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/123)",
                "After fix: 65 tests passed; before fix: repro failed.",
                "65/65",
                "cf5ddd58adab",
                "6229120662bb",
                "Closes #16247",
                "anthropic-claude-opus-5-5",
                "CI:",
                "<details><summary>Cook run</summary>",
                "- Gate 1: tree `645eaae2998d0612cd2f08c977a31b49c06fec7d`",
            ] {
                assert_eq!(rendered.matches(fact).count(), 1, "{fact}: {rendered}");
            }
            for forbidden in [
                "source_refs[",
                "artifact_refs[",
                "Task objective:",
                "Verified candidate scope",
                "operator-only reference",
                "\\`",
                "\\_",
                "Used for: AI disclosure:",
                "gate-1",
            ] {
                assert!(!rendered.contains(forbidden), "{forbidden}: {rendered}");
            }
            assert!(
                rendered.contains("\n- CI: pending") && !rendered.contains("\n\n- CI: pending"),
                "CI must continue the verification list without a blank line: {rendered}"
            );
        }
        // Shell programs are retained in the run, not dumped into the body.
        assert!(!body.contains(gate_command.trim_end()));
        assert_eq!(body.matches("## AI disclosure").count(), 1);
        for (cook_seconds, expected_line) in [
            (Some(872), "Tool: Homeboy Cook. Agent: Homeboy (pi). Model: anthropic-claude-opus-5-5. Cook time: 14m32s."),
            (None, "Tool: Homeboy Cook. Agent: Homeboy (pi). Model: anthropic-claude-opus-5-5."),
        ] {
            value.ai_assistance.cook_seconds = cook_seconds;
            let rendered = render_review_dossier(&value, &default_profile());
            assert_eq!(
                rendered.lines().find(|line| line.starts_with("Tool: ")),
                Some(expected_line)
            );
        }
        assert_eq!(body.matches("## AI assistance").count(), 0);
        for retired in ["## How to test", "\\`", "\\_"] {
            assert!(!body.contains(retired), "retired `{retired}` in {body}");
        }
        assert!(
            body.chars().count() < 2_500,
            "{} chars: {body}",
            body.chars().count()
        );
    }

    #[test]
    fn review_form_retains_measurements_and_missing_evidence_is_explicit() {
        let form: AiFilledReviewForm = serde_json::from_value(serde_json::json!({
            "pr_title": "fix(cook): retain evidence",
            "summary": "Retain measurements.",
            "what_changed": ["Render evidence."],
            "completion": "complete",
            "evidence_required": true,
            "used_for": "Implemented the fix and regression tests.",
            "evidence": [{"summary": "Before: 50 ms; after: 10 ms."}]
        }))
        .unwrap();
        form.validate(PrTitlePolicy::ConventionalCommit).unwrap();
        let mut value = dossier();
        value.evidence = form.evidence;
        let body = render_review_dossier(&value, &default_profile());
        assert!(body.contains("## Evidence\n- Before: 50 ms; after: 10 ms."));
        value.evidence.clear();
        assert!(render_review_dossier(&value, &default_profile()).contains("Evidence is missing"));
    }

    #[test]
    fn disclosure_names_served_model_from_real_pi_response_fixture() {
        // Captured Pi response metadata; assistant text was replaced with a
        // false self-report to prove disclosure ignores agent-written text.
        let session = include_str!("agent_task_provider/fixtures/pi-session.jsonl");
        let served = crate::agent_task_provider::pi_response::served_models(session.as_bytes());
        assert_eq!(served, ["gpt-6.1-sol"]);
        let aggregate = serde_json::from_value(serde_json::json!({
            "plan_id": "pi-fixture", "status": "succeeded", "totals": {"skipped": 0},
            "outcomes": [{ "task_id": "cook-homeboy", "status": "succeeded",
                "metadata": { "model": "cook-heavy", "served_models": served } }]
        }))
        .expect("real Pi session normalized into aggregate");
        let mut record = crate::agent_task_lifecycle::AgentTaskRunRecord::new_queued(
            "pi-fixture",
            "pi-fixture",
            "plan.json",
            "2026-10-23T02:29:33Z",
        );
        crate::agent_task_lifecycle::project_outcome_models(&mut record, &aggregate);
        let persisted = serde_json::to_vec(&record).expect("durable run serialization");
        let record: crate::agent_task_lifecycle::AgentTaskRunRecord =
            serde_json::from_slice(&persisted).expect("durable run read");
        assert_eq!(record.served_models, ["gpt-6.1-sol"]);
        let mut value = dossier();
        value.ai_assistance.model = crate::execution_provenance::render_execution_provenance(
            &crate::execution_provenance::ExecutionProvenance {
                tool: "pi".into(),
                route: "cook-heavy".into(),
                served_models: record.served_models,
            },
        );
        let body = render_review_dossier(&value, &default_profile());
        assert!(
            body.contains("Pi · route cook-heavy · served gpt-6.1-sol"),
            "{body}"
        );
        assert!(!body.contains("claude-opus-5-5"), "{body}");
    }

    #[test]
    fn prose_keeps_markdown_but_neutralizes_html_and_headings() {
        assert_eq!(
            prose("Use `Vec<String>` and **bold** [docs](https://example.com/a_b)"),
            "Use `Vec<String>` and **bold** [docs](https://example.com/a_b)"
        );
        assert_eq!(
            prose("Returns Vec<String> <img src=x onerror=y> <https://example.com>"),
            "Returns Vec&lt;String> &lt;img src=x onerror=y> <https://example.com>"
        );
        assert_eq!(prose("keep <!-- hidden --> this"), "keep  this");
        assert_eq!(prose("## Forged section"), "\\## Forged section");
        assert_eq!(prose("   # indented"), "\\# indented");
    }

    /// #20479: a `--verify-file verify.sh` gate and a `--verify 'npm run lint'`
    /// gate render as two distinct lines named by their labels.
    #[test]
    fn verification_lists_each_gate_under_its_label() {
        use crate::agent_task_gate::{
            apply_gate_input_source_labels, AgentTaskGateInputSource, AgentTaskGateRevealPolicy,
            AgentTaskGateVisibility,
        };
        use sha2::{Digest, Sha256};

        let file_program = "tests=$(git diff --name-only main -- tests)\nfor test in $tests; do sh \"$test\"; done\n";
        let source = |program: &str, kind: &str, path: Option<&str>| AgentTaskGateInputSource {
            require_pass: false,
            cook_base_diff_only: false,
            visibility: AgentTaskGateVisibility::Visible,
            source_kind: kind.into(),
            path: path.map(str::to_string),
            sha256: format!("sha256:{:x}", Sha256::digest(program.as_bytes())),
            size_bytes: program.len() as u64,
            redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
            label: None,
        };
        let sources = [
            source(file_program, "file", Some("checks/verify.sh")),
            source("npm run lint", "inline", None),
        ];
        let mut proof = promotion(file_program, "candidate-tree");
        let mut lint = proof.deterministic_gates[0].clone();
        lint.id = "gate-2".into();
        lint.command = crate::agent_task_gate::legacy_gate_argv("npm run lint");
        proof.deterministic_gates.push(lint);
        apply_gate_input_source_labels(&mut proof.deterministic_gates, &sources);

        let mut value = dossier();
        value.verified_base = None;
        value.verified_commands = verified_commands_from_promotion(&proof);
        let body = render_review_dossier(&value, &default_profile());

        for expected in [
            "- `verify.sh`: passed (175/177), duration not recorded; [retained gate evidence](#cook-gate-output-1).",
            "- `npm run lint`: passed (175/177), duration not recorded; [retained gate evidence](#cook-gate-output-2).",
        ] {
            assert!(
                body.lines().any(|line| line == expected),
                "expected `{expected}` in:\n{body}"
            );
        }
        assert!(!body.contains("- `tests=$("), "{body}");
    }

    /// #20799: a controller-injected changed-component gate renders under its
    /// short label even after its base placeholder is bound, and an unlabeled
    /// 10 KB program renders a bounded name, never the whole script.
    #[test]
    fn verification_names_long_gate_programs_within_bound() {
        use crate::agent_task_gate::{
            apply_gate_input_source_labels, legacy_gate_argv, AgentTaskGateInputSource,
            AgentTaskGateRevealPolicy, AgentTaskGateVisibility, VerifyGateOptions,
        };
        use sha2::{Digest, Sha256};

        let component_loop = |base: &str| {
            let gates: Vec<String> = (0..40)
                .map(|i| {
                    format!(
                        "if git diff --quiet --no-renames {base} -- ':(literal)plugins/extrachill-{i}'; then :; else changed=$?; if [ \"$changed\" -gt 1 ]; then exit \"$changed\"; fi; HOMEBOY_LINT_BASE={base} homeboy --placement local review lint extrachill-{i} --path plugins/extrachill-{i} --changed-since {base} || exit $?; fi"
                    )
                })
                .collect();
            format!("( {} )", gates.join("; "))
        };
        let declared = component_loop("__HOMEBOY_COOK_BASE_SHA__");
        let label = "changed-component lint (40 components)";
        let mut options = VerifyGateOptions {
            verify: vec![declared.clone()],
            input_sources: vec![AgentTaskGateInputSource {
                require_pass: false,
                cook_base_diff_only: false,
                visibility: AgentTaskGateVisibility::Visible,
                source_kind: "homeboy-injected".into(),
                path: None,
                sha256: format!("sha256:{:x}", Sha256::digest(declared.as_bytes())),
                size_bytes: declared.len() as u64,
                redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
                label: Some(label.into()),
            }],
            ..Default::default()
        };
        let base = "135d0922366cf811a540325b6e8dbc9178e849c8";
        options.bind_programs(|program| program.replace("__HOMEBOY_COOK_BASE_SHA__", base));
        let injected = options.verify[0].clone();
        assert!(injected.len() > 10_000 && injected.contains(base));

        let unlabeled = component_loop("main");
        assert!(unlabeled.len() > 10_000);
        let mut proof = promotion(&injected, "candidate-tree");
        proof.deterministic_gates[0].command = legacy_gate_argv(&injected);
        let mut other = proof.deterministic_gates[0].clone();
        other.id = "gate-2".into();
        other.command = legacy_gate_argv(&unlabeled);
        proof.deterministic_gates.push(other);
        apply_gate_input_source_labels(&mut proof.deterministic_gates, &options.input_sources);
        // Retained evidence keeps the full program; only the name shrinks.
        assert!(proof.deterministic_gates[1]
            .command
            .iter()
            .any(|part| part == &unlabeled));

        let mut value = dossier();
        value.verified_base = None;
        value.verified_commands = verified_commands_from_promotion(&proof);
        let body = render_review_dossier(&value, &default_profile());

        let expected = format!(
            "- `{label}`: passed (175/177), duration not recorded; [retained gate evidence](#cook-gate-output-1)."
        );
        assert!(
            body.lines().any(|line| line == expected),
            "expected `{expected}` in:\n{body}"
        );
        let unlabeled_line = body
            .lines()
            .find(|line| line.ends_with("(#cook-gate-output-2)."))
            .unwrap_or_else(|| panic!("unlabeled gate line in:\n{body}"));
        let name = unlabeled_line
            .strip_prefix("- `")
            .and_then(|line| line.split_once("`: "))
            .map(|(name, _)| name)
            .unwrap_or_else(|| panic!("gate name in `{unlabeled_line}`"));
        assert!(name.chars().count() <= 120, "{name}");
        assert!(
            name.starts_with("( if git diff") && name.ends_with('…'),
            "{name}"
        );
        assert!(body.len() < 4_000, "{body}");
    }

    #[test]
    fn verification_line_names_the_command_not_a_materialized_verify_file() {
        use crate::agent_task_gate::{
            apply_gate_input_source_labels, legacy_gate_argv, AgentTaskGateInputSource,
            AgentTaskGateReport, AgentTaskGateRevealPolicy, AgentTaskGateVisibility,
        };
        use sha2::{Digest, Sha256};

        let studio_gate = "bash -c '\nset -e\nnpm ci\nnpm run test:unit\n'\n";
        let materialized = format!("1-verify-{}.txt", "d2ce71".repeat(8));
        // (verify-file path, program, expected rendered line)
        let cases = [
            (
                Some(format!("gates/{materialized}")),
                studio_gate,
                "- `npm ci; npm run test:unit`: passed, 1200 ms; [retained gate evidence](#cook-gate-output-1).",
            ),
            (
                None,
                studio_gate,
                "- `npm ci; npm run test:unit`: passed, 1200 ms; [retained gate evidence](#cook-gate-output-1).",
            ),
            (
                None,
                "sh -c \"cargo test -p widget\"",
                "- `cargo test -p widget`: passed, 1200 ms; [retained gate evidence](#cook-gate-output-1).",
            ),
        ];
        for (path, program, expected_line) in cases {
            let sources: Vec<AgentTaskGateInputSource> = path
                .map(|path| AgentTaskGateInputSource {
                    require_pass: false,
                    cook_base_diff_only: false,
                    label: None,
                    visibility: AgentTaskGateVisibility::Visible,
                    source_kind: "file".into(),
                    path: Some(path),
                    sha256: format!("sha256:{:x}", Sha256::digest(program.as_bytes())),
                    size_bytes: program.len() as u64,
                    redaction_policy: AgentTaskGateRevealPolicy::FullEvidence,
                })
                .into_iter()
                .collect();
            let mut gates = vec![AgentTaskGateReport::skipped(
                "gate-1",
                legacy_gate_argv(program),
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
                "none",
            )];
            apply_gate_input_source_labels(&mut gates, &sources);
            let results: Vec<HomeboyGateResult> =
                gates.into_iter().map(HomeboyGateResult::from).collect();

            let mut proof = promotion(program, "candidate-tree");
            proof.deterministic_gates[0].stdout = "unit tests passed\n".into();
            let verified = verified_commands_from_promotion(&proof);
            assert_eq!(verified.len(), 1);
            assert_eq!(verified[0].output, "unit tests passed");

            let mut value = dossier();
            value.verified_base = None;
            value.verified_commands = vec![AgentTaskReviewVerifiedCommand {
                label: None,
                elapsed_ms: Some(1200),
                command: program.into(),
                status: "succeeded".into(),
                test_execution_outcome: verified[0].test_execution_outcome,
                candidate_commit: "565192a0000000000000000000000000000000000".into(),
                candidate_tree: "645eaae2998d0612cd2f08c977a31b49c06fec7d".into(),
                evidence_ref: "gate-1".into(),
                output: verified[0].output.clone(),
                total: None,
                passed: None,
                failed: None,
                ignored: None,
            }];
            enrich_dossier(&mut value, &[], &results);

            let body = render_review_dossier(&value, &default_profile());
            assert!(
                body.lines().any(|line| line == expected_line),
                "expected `{expected_line}` in:\n{body}"
            );
            assert!(!body.contains("1-verify-"), "{body}");
            assert!(!body.contains("evidence link unavailable"), "{body}");
            assert!(!body.contains("bash -c '"), "{body}");
            assert!(body.contains("<a id=\"cook-gate-output-1\"></a>"), "{body}");
            assert!(body.contains("<pre>unit tests passed</pre>"), "{body}");

            value.verified_commands[0].output.clear();
            let without_output = render_review_dossier(&value, &default_profile());
            assert!(!without_output.contains("evidence link unavailable"));
            assert!(!without_output.contains("#cook-gate-output-1"));
            assert!(without_output.contains("[retained gate metadata](#cook-run)"));
        }
    }

    /// #19678: the rendered gate section for passed, inherited-failure and
    /// failed gates — one verdict, then one line per gate.
    #[test]
    fn gate_section_snapshot_for_passed_inherited_and_failed_gates() {
        let passed = AgentTaskReviewVerifiedCommand {
            label: None,
            elapsed_ms: Some(1200),
            command: "cargo test -p widget".into(),
            status: "succeeded".into(),
            test_execution_outcome: Some(
                homeboy_engine_primitives::test_execution::TestExecutionOutcome::Passed,
            ),
            candidate_commit: "565192a0000000000000000000000000000000000".into(),
            candidate_tree: "645eaae2998d0612cd2f08c977a31b49c06fec7d".into(),
            evidence_ref: "https://github.com/Extra-Chill/homeboy/actions/runs/1".into(),
            output: String::new(),
            total: Some(4),
            passed: Some(4),
            failed: Some(0),
            ignored: Some(0),
        };
        let unconfirmed = AgentTaskReviewVerifiedCommand {
            command: "bash -c 'set -e\ncargo fmt --all --check\n'".into(),
            test_execution_outcome: None,
            elapsed_ms: Some(300),
            total: None,
            passed: None,
            failed: None,
            ignored: None,
            ..passed.clone()
        };
        let inherited = AgentTaskReviewInheritedFailure {
            label: None,
            command: "npm test".into(),
            elapsed_ms: Some(4500),
            base_sha: "6229120662bb1f753d8e8657c391d4875a31273f".into(),
            failing_tests: vec!["suite::flaky".into()],
            evidence_ref: "gate-3".into(),
        };
        let failed = AgentTaskReviewFailedGate {
            label: None,
            command: "cargo clippy".into(),
            elapsed_ms: Some(800),
            output_tail: "error: unused variable".into(),
        };
        let section = |value: &AgentTaskReviewDossier| {
            let body = render_review_dossier(value, &default_profile());
            let verification = body
                .split("## Verification\n")
                .nth(1)
                .unwrap_or_else(|| panic!("no Verification section in {body}"));
            let end = verification.find("\n\n<a id=\"cook-run\"").unwrap();
            verification[..end].to_string()
        };
        let mut value = dossier();
        value.verified_base = Some(AgentTaskReviewVerifiedBase {
            branch: "main".into(),
            sha: inherited.base_sha.clone(),
            publication_sha: Some(inherited.base_sha.clone()),
            behind_by: None,
            base_move: None,
        });
        value.verified_commands = vec![passed, unconfirmed];

        assert_eq!(
            section(&value),
            "All gates passed on `565192a00000`. Base `main`@`6229120662bb` unchanged.\n\n\
             - `cargo test -p widget`: passed (4/4), 1200 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - `cargo fmt --all --check`: passed, 300 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - CI: pending"
        );

        value.inherited_failures = vec![inherited];
        assert_eq!(
            section(&value),
            "Passed on `565192a00000`; `npm test` fails identically on base. Base `main`@`6229120662bb` unchanged.\n\n\
             - `cargo test -p widget`: passed (4/4), 1200 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - `cargo fmt --all --check`: passed, 300 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - `npm test`: inherited, 4500 ms; 1 test also fails on base `main`@`6229120662bb`.\n  \
             - `suite::flaky`\n\
             - CI: pending"
        );

        value.failed_gates = vec![failed];
        assert_eq!(
            section(&value),
            "Failed on `565192a00000`: `cargo clippy` fails. Base `main`@`6229120662bb` unchanged.\n\n\
             - `cargo test -p widget`: passed (4/4), 1200 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - `cargo fmt --all --check`: passed, 300 ms; [retained gate evidence](https://github.com/Extra-Chill/homeboy/actions/runs/1).\n\
             - `npm test`: inherited, 4500 ms; 1 test also fails on base `main`@`6229120662bb`.\n  \
             - `suite::flaky`\n\
             - `cargo clippy`: failed, 800 ms.\n\n      \
             error: unused variable\n\
             - CI: pending"
        );
    }

    #[test]
    fn verification_reports_an_advanced_base_once() {
        let mut value = dossier();
        value.verified_commands = valid_form()
            .verify_against_promotion(&promotion("cargo test connection", "candidate-tree"))
            .expect("fixture gate evidence");
        value.verified_base = Some(AgentTaskReviewVerifiedBase {
            branch: "main".into(),
            sha: "6229120662bb1f753d8e8657c391d4875a31273f".into(),
            publication_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            behind_by: None,
            base_move: None,
        });
        let body = render_review_dossier(&value, &default_profile());
        assert!(
            body.contains("Base `main`@`6229120662bb` advanced to `aaaaaaaaaaaa`."),
            "{body}"
        );
        assert_eq!(body.matches("6229120662bb").count(), 1, "{body}");

        if let Some(base) = value.verified_base.as_mut() {
            base.behind_by = Some(19);
        }
        let body = render_review_dossier(&value, &default_profile());
        assert!(
            body.contains(
                "Base `main`@`6229120662bb` advanced to `aaaaaaaaaaaa` (base_behind_by: 19)."
            ),
            "{body}"
        );
    }

    #[test]
    fn signature_is_plain_and_absent_when_ai_was_not_used() {
        let mut value = dossier();
        value.ai_assistance.model = "served-model (tier heavy)".into();
        let body = render_review_dossier(&value, &default_profile());
        assert_eq!(body.matches("served-model").count(), 1);
        assert!(!body.contains("## AI assistance"));
        assert!(!body.contains("Used for:"));
        assert!(!body.contains("(tier "));
        value.ai_assistance.used = false;
        let body = render_review_dossier(&value, &default_profile());
        assert!(!body.contains("Tool:"));
        assert!(body.starts_with("Closes #8058\n"));
    }

    #[test]
    fn review_form_parses_minimal_and_undeclared_keys() {
        // `compatibility` is not declared; providers still send it.
        let outputs = serde_json::json!({ "review_form": {
            "pr_title": "fix(agent-task): guard reload path",
            "summary": "Guard reloads.",
            "what_changed": ["Added the guard."],
            "compatibility": "Additive.",
            "completion": "complete"
        }});
        let form = AiFilledReviewForm::from_outcome_outputs(&outputs)
            .expect("undeclared keys parse")
            .expect("form present");
        form.validate(PrTitlePolicy::ConventionalCommit)
            .expect("minimal form validates");
    }

    #[test]
    fn renderer_uses_github_closing_syntax_and_escapes_structural_markdown() {
        let mut value = dossier();
        value.summary =
            "# heading > quote - list 1. ordered ``` fence [link](x) <!-- comment".into();
        value
            .source_relationships
            .push(AgentTaskReviewIssueRelationship {
                kind: AgentTaskReviewIssueRelationshipKind::RelatesTo,
                reference: "owner/repo#9".into(),
                explicit_close: false,
            });
        let body = render_review_dossier(&value, &default_profile());
        assert_eq!(body, render_review_dossier(&value, &default_profile()));
        assert!(
            body.starts_with("Closes #8058\nRelates to owner/repo#9\n\n## Summary"),
            "{body}"
        );
        assert!(body.contains("- `cargo test dossier`; expect passes."));
        assert!(!body.contains("Publication intent"));
        assert!(body.contains("Closes #8058"));
        assert!(body.contains("Relates to owner/repo#9"));
        assert!(!body.contains("Closes: #8058"));
        assert!(
            body.contains(
                "## Summary\n\\# heading > quote - list 1. ordered ``` fence [link](x) \n"
            ),
            "{body}"
        );
        assert!(!body.contains("<!--"), "{body}");
    }
    #[test]
    fn overrides_apply_and_keep_provenance() {
        let mut value = dossier();
        value.overrides.push(AgentTaskReviewOverride {
            target: AgentTaskReviewOverrideTarget::Summary,
            value: "Override".into(),
            provenance: "operator".into(),
        });
        value.apply_overrides().unwrap();
        assert_eq!(value.summary, "Override");
        assert_eq!(value.overrides[0].provenance, "operator");
    }
    #[test]
    fn rejects_injection_and_bad_issue_refs() {
        let mut value = dossier();
        value.summary = "ok\n## injected".into();
        assert!(value.validate(&default_profile()).is_err());
        let mut value = dossier();
        value.source_relationships[0].reference = "https://evil.test/issues/1".into();
        assert!(value.validate(&default_profile()).is_err());
    }

    #[test]
    fn homeboy_tool_disclosure_attributes_the_orchestrator() {
        assert_eq!(
            homeboy_tool_disclosure("Pi (openai/gpt-5.6-terra)"),
            "Homeboy (Pi (openai/gpt-5.6-terra))"
        );
        // Idempotent and empty-safe.
        assert_eq!(homeboy_tool_disclosure("Homeboy (Pi)"), "Homeboy (Pi)");
        assert_eq!(homeboy_tool_disclosure(""), "");
    }

    #[test]
    fn reviewer_url_diagnostic_identifies_the_url_and_its_provenance() {
        let mut value = dossier();
        value.evidence.push(AgentTaskReviewEvidence {
            summary: "durable artifact retained for operators".into(),
            url: Some("homeboy://agent-task/run/run-9568/artifacts".into()),
        });

        let error = value
            .validate(&default_profile())
            .expect_err("internal URL is not reviewer-resolvable");

        assert!(error
            .message
            .contains("homeboy://agent-task/run/run-9568/artifacts"));
        assert!(error
            .message
            .contains("durable artifact retained for operators"));
    }

    #[test]
    fn public_contract_url_diagnostic_identifies_the_url_and_source() {
        let mut value = dossier();
        value
            .changed_public_contracts
            .push(AgentTaskPublicContract {
                id: "api.widget.render".into(),
                summary: "Changes the rendered result.".into(),
            });
        let mut evidence = public_contract_evidence();
        evidence.external_usage.source = "Internal durable artifact".into();
        evidence.external_usage.url = "homeboy://agent-task/run/run-9568/artifacts".into();
        value.public_contract_evidence = Some(evidence);

        let error = value
            .validate(&default_profile())
            .expect_err("internal public-contract URL is not reviewer-resolvable");

        assert!(error
            .message
            .contains("homeboy://agent-task/run/run-9568/artifacts"));
        assert!(error.message.contains("Internal durable artifact"));
    }

    fn public_contract_evidence() -> AgentTaskPublicContractEvidence {
        AgentTaskPublicContractEvidence {
            compatibility_impact: "Existing callers retain their supported behavior.".into(),
            external_consumer_impact: "External consumers must review the declared change.".into(),
            external_usage: AgentTaskExternalUsageEvidence {
                status: AgentTaskExternalUsageStatus::Completed,
                source: "Repository-wide usage search".into(),
                limitations: "Search only covers the indexed source repositories.".into(),
                url: "https://github.com/example/project/issues/1".into(),
            },
        }
    }

    #[test]
    fn declared_public_contract_requires_complete_reviewer_evidence() {
        let mut value = dossier();
        value
            .changed_public_contracts
            .push(AgentTaskPublicContract {
                id: "api.widget.render".into(),
                summary: "Changes the rendered result.".into(),
            });
        assert!(value.validate(&default_profile()).is_err());

        value.public_contract_evidence = Some(public_contract_evidence());
        value
            .validate(&default_profile())
            .expect("complete evidence");
        assert!(!render_review_dossier(&value, &default_profile())
            .contains("unavailable_manual_review"));
    }

    #[test]
    fn public_contract_evidence_rejects_malformed_or_local_only_proof() {
        let mut value = dossier();
        value
            .changed_public_contracts
            .push(AgentTaskPublicContract {
                id: "api.widget.render".into(),
                summary: "Changes the rendered result.".into(),
            });
        let mut evidence = public_contract_evidence();
        evidence.external_usage.source.clear();
        value.public_contract_evidence = Some(evidence);
        assert!(value.validate(&default_profile()).is_err());

        let mut evidence = public_contract_evidence();
        evidence.external_usage.url = "https://localhost/evidence".into();
        value.public_contract_evidence = Some(evidence);
        assert!(value.validate(&default_profile()).is_err());
    }

    #[test]
    fn unavailable_manual_review_is_accepted_with_durable_evidence() {
        let mut value = dossier();
        value
            .changed_public_contracts
            .push(AgentTaskPublicContract {
                id: "api.widget.render".into(),
                summary: "Changes the rendered result.".into(),
            });
        let mut evidence = public_contract_evidence();
        evidence.external_usage.status = AgentTaskExternalUsageStatus::UnavailableManualReview;
        value.public_contract_evidence = Some(evidence);
        value
            .validate(&default_profile())
            .expect("manual review outcome");
        assert!(
            render_review_dossier(&value, &default_profile()).contains("unavailable_manual_review")
        );
    }

    #[test]
    fn test_instructions_are_required_even_when_profile_does_not_require_them() {
        let mut value = dossier();
        value.how_to_test.clear();
        let profile = AgentTaskReviewProfile {
            required_sections: vec![AgentTaskReviewSectionId::Summary],
            ..Default::default()
        };
        assert!(value.validate(&profile).is_err());

        let hidden = AgentTaskReviewProfile {
            hidden_sections: vec![AgentTaskReviewSectionId::Verification],
            ..Default::default()
        };
        assert!(validate_profile(&hidden).is_err());
    }

    #[test]
    fn renderer_omits_operator_only_references() {
        let mut value = dossier();
        value.summary = "Inspect http://localhost:8888 at /Users/chris/repo using runner-artifact://gate and agent-task-1234".into();
        value.how_to_test[0].command =
            "cargo test --manifest-path /tmp/repo/Cargo.toml file:///private/repo".into();
        value.evidence.push(AgentTaskReviewEvidence {
            summary:
                "Durable evidence homeboy://agent-task/run/agent-task-1234 from cook-8058-attempt-1"
                    .into(),
            url: None,
        });

        let body = render_review_dossier(&value, &default_profile());

        for forbidden in [
            "localhost",
            "/Users/chris/repo",
            "runner-artifact://",
            "homeboy://",
            "agent-task-1234",
            "cook-8058-attempt-1",
            "/tmp/repo",
            "file:///private/repo",
        ] {
            assert!(!body.contains(forbidden), "leaked {forbidden}: {body}");
        }
        assert!(!body.contains("Inspect"), "{body}");
        assert!(!body.contains("operator-only reference"), "{body}");
        // A reviewer step that cannot run outside the operator's machine is dropped.
        assert!(!body.contains("Run `cargo test"), "{body}");
    }

    #[test]
    fn reviewer_sanitization_rejects_assignment_values_and_space_delimited_credentials() {
        for value in [
            "root=/private/repo",
            "path=~/workspace",
            "BASE_URL=http://127.0.0.1:8080 cargo test",
            "--source=file:///private/repo cargo test",
            "API_URL=https://token@example.com/path cargo test",
            "--token ghp_secret cargo test",
            "https://token@example.com/evidence",
            "https://example.com/evidence?token=secret",
            "--report=https://example.com/evidence?api_key=secret cargo test",
            "https://10.0.0.1/evidence",
            "https://192.168.1.1/evidence",
            "https://172.16.0.1/evidence",
            "https://review.internal/evidence",
            "https://review.local/evidence",
            "https://review.test/evidence",
            "API_KEY=secret cargo test",
        ] {
            assert!(!reviewer_runnable_command(value), "accepted {value}");
            let rendered = reviewer_text(value);
            assert!(
                rendered.is_empty(),
                "rendered unsafe reviewer claim: {value} -> {rendered}"
            );
        }

        let mut value = dossier();
        value.evidence.push(AgentTaskReviewEvidence {
            summary: "private".into(),
            url: Some("https://example.com/evidence?token=secret".into()),
        });
        assert!(value.validate(&default_profile()).is_err());
    }

    /// #15672: the admission report and the reviewer-safe predicate are one
    /// rule set, so every rejected command names its tokens and every accepted
    /// command names none.
    #[test]
    fn reviewer_unsafe_tokens_name_each_rejected_token_and_its_rule() {
        let tokens = reviewer_unsafe_tokens(
            "cargo test > /tmp/x.$$ && curl http://localhost:5432 --token t && rm /tmp/x.$$",
        );
        assert_eq!(
            tokens,
            vec![
                ReviewerUnsafeToken {
                    token: "/tmp/x.$$".into(),
                    rule: RULE_LOCAL_PATH,
                },
                ReviewerUnsafeToken {
                    token: "http://localhost:5432".into(),
                    rule: RULE_LOCAL_HOST,
                },
                ReviewerUnsafeToken {
                    token: "--token".into(),
                    rule: RULE_CREDENTIAL,
                },
            ]
        );
        for value in [
            "cargo test > /tmp/x.$$",
            "BASE_URL=http://127.0.0.1:8080 cargo test",
            "API_KEY=secret cargo test",
            "cargo test",
            "STATIC_SITE_IMPORTER_WP_ROOT=/Users/chris/wp cargo test importer",
            "curl https://example.com/evidence",
        ] {
            assert_eq!(
                reviewer_safe_command(value).is_none(),
                !reviewer_unsafe_tokens(value).is_empty(),
                "predicate and report disagree for {value}"
            );
        }
    }

    /// #20235: standard device paths are portable on every runner, standalone
    /// or as a redirect target; other absolute paths stay machine-local.
    #[test]
    fn reviewer_safe_command_accepts_portable_device_paths() {
        for value in [
            "cargo test > /dev/null",
            "cargo test 2> /dev/stderr",
            "cargo test &> /dev/null",
            "bash check.sh < /dev/stdin",
            "cargo test > /dev/stdout",
            "bash check.sh /dev/fd/3",
            "cargo test 2>/dev/null",
            "cargo test --output=/dev/null",
        ] {
            assert!(
                reviewer_unsafe_tokens(value).is_empty(),
                "rejected {value}: {:?}",
                reviewer_unsafe_tokens(value)
            );
            assert_eq!(reviewer_safe_command(value).as_deref(), Some(value));
        }
        let path = tempfile::NamedTempFile::new().unwrap();
        let command = format!("cargo test 2>{}", path.path().display());
        assert!(reviewer_safe_command(&command).is_none(), "{command}");
    }

    /// #18515: a heredoc body is another program's stdin, so its comments,
    /// regex literals and root-relative strings are not reviewer paths; the
    /// shell line feeding it and home paths or credentials in the body are.
    #[test]
    fn reviewer_scan_reads_heredoc_bodies_as_data() {
        let php = "set -e\nphp <<'PHP'\n<?php\n// fixture\n$re = '/\\.ssi-(?:form|node)-[a-f0-9]{12}/';\nrequire $root . '/tests/fixtures/core-html-api.php';\necho '<a href=\"/events/\">Events</a>';\nPHP";
        assert_eq!(reviewer_safe_command(php).as_deref(), Some(php));
        for (gate, token) in [
            ("php /tmp/x.php <<'PHP'\n<?php\nPHP", "/tmp/x.php"),
            (
                "php <<'PHP'\nrequire '/Users/chris/wp/load.php';\nPHP",
                "'/Users/chris/wp/load.php';",
            ),
            ("php <<'PHP'\n$k = 'token=abc';\nPHP", "'token=abc';"),
        ] {
            let tokens = reviewer_unsafe_tokens(gate);
            assert_eq!(tokens.len(), 1, "{gate}: {tokens:?}");
            assert_eq!(tokens[0].token, token, "{gate}");
            assert!(reviewer_safe_command(gate).is_none(), "{gate}");
        }
    }

    #[test]
    fn reviewer_safe_command_redacts_inline_local_paths_as_environment_references() {
        let original = "STATIC_SITE_IMPORTER_WP_ROOT=/Users/chris/wp cargo test importer";
        let safe = reviewer_safe_command(original).expect("safe reviewer equivalent");
        assert_eq!(
            safe,
            "STATIC_SITE_IMPORTER_WP_ROOT=\"${STATIC_SITE_IMPORTER_WP_ROOT}\" cargo test importer"
        );
        assert!(!safe.contains("/Users"));
        assert!(reviewer_runnable_command(&safe));
        assert!(reviewer_runnable_command(original));
        assert!(reviewer_safe_command("root=/private/repo").is_none());
        assert!(reviewer_safe_command("path=~/workspace").is_none());
        assert!(reviewer_safe_command("cargo test --token secret").is_none());
    }

    #[test]
    fn reviewer_urls_reject_non_public_hosts() {
        for value in [
            "https://localhost/x",
            "https://sub.localhost/x",
            "https://127.0.0.1/x",
            "https://10.0.0.1/x",
            "https://192.168.1.1/x",
            // Cloud instance metadata endpoint, the classic SSRF target.
            "https://169.254.169.254/x",
            // IPv6 literals: `host_str` yields the bracketed form, which used to
            // fall through the IP-literal check and be treated as a DNS name.
            "https://[::1]/x",
            "https://[::]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://[fe80::1]/x",
            "https://[fd00::1]/x",
        ] {
            assert!(
                validate_reviewer_url("evidence.url", value, "test").is_err(),
                "accepted non-public reviewer URL {value}"
            );
        }

        // The guard must not over-tighten: ordinary public evidence still passes.
        for value in [
            "https://example.com/evidence",
            "https://github.com/owner/repo/pull/1#issuecomment-2",
        ] {
            assert!(
                validate_reviewer_url("evidence.url", value, "test").is_ok(),
                "rejected legitimate public reviewer URL {value}"
            );
        }

        // IPv6 literals are now operator-only, matching the IPv4 literal policy.
        assert!(!is_reviewer_url("https://[::1]/evidence"));

        // Agent evidence keeps its summary and drops a URL reviewers cannot
        // open, so the dossier validates instead of failing finalization.
        for (url, kept) in [
            ("file:///home/agent/run/findings.json", None),
            ("https://127.0.0.1/x", None),
            (
                "https://example.com/evidence",
                Some("https://example.com/evidence"),
            ),
        ] {
            let evidence = AgentTaskReviewEvidence {
                summary: "Acceptance run".into(),
                url: Some(url.into()),
            }
            .for_reviewers();
            assert_eq!(
                (evidence.summary.as_str(), evidence.url.as_deref()),
                ("Acceptance run", kept)
            );
            let mut value = dossier();
            value.evidence.push(evidence);
            value.validate(&default_profile()).unwrap();
        }

        // The rejection reaches the real validation boundary, not just the helper.
        let mut value = dossier();
        value.evidence.push(AgentTaskReviewEvidence {
            summary: "loopback".into(),
            url: Some("https://[::1]/evidence".into()),
        });
        assert!(value.validate(&default_profile()).is_err());
    }

    #[test]
    fn reviewer_commands_allow_colon_bearing_tokens_but_reject_url_references() {
        for value in [
            "npm run test:browser-scenarios",
            "mvn verify -DskipTests=false:test",
            "cargo test feature:browser-scenarios",
        ] {
            assert!(reviewer_runnable_command(value), "rejected {value}");
        }

        for value in [
            "curl http://example.com/evidence",
            "curl https://localhost:8888/evidence",
            "cargo test file:///private/repo",
            "cargo test --token secret",
        ] {
            assert!(!reviewer_runnable_command(value), "accepted {value}");
        }
    }

    #[test]
    fn configured_profile_is_loaded_canonically_and_invalid_policy_fails_closed() {
        let directory = tempfile::tempdir().expect("temporary component");
        std::fs::write(
            directory.path().join("homeboy.json"),
            r#"{"id":"review-profile-test","review_profile":{"required_sections":["summary"],"hidden_sections":["summary"]}}"#,
        )
        .expect("portable config");
        assert!(resolve_review_profile(None, directory.path().to_str().expect("path")).is_err());
    }

    #[test]
    fn explicit_unknown_review_profile_component_fails_before_path_discovery() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let directory = tempfile::tempdir().expect("temporary component");
            std::fs::write(
                directory.path().join("homeboy.json"),
                r#"{"id":"path-owned-component"}"#,
            )
            .expect("portable config");

            let error = resolve_review_profile(
                Some("unknown-component"),
                directory.path().to_str().expect("path"),
            )
            .expect_err("unknown explicit component must fail");
            assert_eq!(error.code.as_str(), "component.not_found");
            assert_eq!(error.details["id"], "unknown-component");
        });
    }

    #[test]
    fn self_review_block_renders_verdict_and_open_findings() {
        let review: crate::agent_task_self_review::AgentTaskSelfReview =
            serde_json::from_value(serde_json::json!({
                "reviewer": "fixture-reviewer/review",
                "candidate_sha": "abc123",
                "execution": "completed",
                "verdict": "block",
                "findings": [{"tool": "fixture", "severity": "error",
                    "message": "Validate the caller", "file": "src/lib.rs", "line": 4}],
            }))
            .expect("self-review evidence");
        let rendered = render_self_review(&review);
        assert!(rendered.starts_with("## Self-review\n"), "{rendered}");
        assert!(rendered.contains("block (completed)"), "{rendered}");
        assert!(
            rendered.contains("src/lib.rs:4 [error] Validate the caller"),
            "{rendered}"
        );
    }
}
