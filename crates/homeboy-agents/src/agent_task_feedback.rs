//! Durable, candidate-bound review feedback for an existing Cook.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::fs::OpenOptions;
use std::path::PathBuf;

use crate::agent_task_lifecycle::AgentTaskRunRecord;
use homeboy_core::{paths, Error, Result};

pub const FEEDBACK_SCHEMA: &str = "homeboy/agent-task-cook-feedback/v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackState {
    Pending,
    Consumed,
    Stale,
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CookFeedback {
    pub idempotency_key: String,
    pub cook_id: String,
    pub candidate_sha: String,
    pub author: String,
    pub source: String,
    pub text: String,
    pub state: FeedbackState,
    pub submitted_at: String,
    #[serde(default)]
    pub consumed_at: Option<String>,
    /// The attempt that received the finding. On a `Pending` finding it names
    /// the attempt whose candidate carries the finding but never published
    /// (#19693): that candidate owes a publication, not another attempt.
    #[serde(default)]
    pub consumed_by_attempt_id: Option<String>,
    #[serde(default)]
    pub stale_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_refusal: Option<FeedbackContinuationRefusal>,
}

/// The last failed admission for this finding, recorded before the job fails.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedbackContinuationRefusal {
    pub run_id: String,
    pub reason: String,
    pub refused_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct FeedbackDocument {
    schema: String,
    cook_id: String,
    #[serde(default)]
    feedback: Vec<CookFeedback>,
}

#[derive(Debug, Clone)]
pub struct CookFeedbackStore {
    data_root: PathBuf,
}

impl CookFeedbackStore {
    pub fn new(data_root: PathBuf) -> Self {
        Self { data_root }
    }

    pub fn from_current_data_root() -> Result<Self> {
        Ok(Self::new(paths::homeboy_data()?))
    }

    fn path(&self, cook_id: &str) -> PathBuf {
        self.data_root
            .join("agent-task-cooks")
            .join(paths::sanitize_path_segment(cook_id))
            .join("feedback.json")
    }

    fn load(&self, cook_id: &str) -> Result<FeedbackDocument> {
        let path = self.path(cook_id);
        if !path.exists() {
            return Ok(FeedbackDocument {
                schema: FEEDBACK_SCHEMA.to_string(),
                cook_id: cook_id.to_string(),
                feedback: Vec::new(),
            });
        }
        let raw = fs::read_to_string(&path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        let document: FeedbackDocument = serde_json::from_str(&raw).map_err(|error| {
            Error::validation_invalid_json(error, Some(path.display().to_string()), Some(raw))
        })?;
        if document.schema != FEEDBACK_SCHEMA || document.cook_id != cook_id {
            return Err(Error::validation_invalid_argument(
                "cook_feedback",
                "durable feedback document does not match its Cook",
                Some(cook_id.to_string()),
                None,
            ));
        }
        Ok(document)
    }

    fn persist(&self, document: &FeedbackDocument) -> Result<()> {
        let path = self.path(&document.cook_id);
        fs::create_dir_all(path.parent().expect("feedback path has parent")).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        homeboy_core::engine::local_files::write_json_file_owner_only(&path, document)
    }

    pub(crate) fn with_lock<T>(
        &self,
        cook_id: &str,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        use fs4::fs_std::FileExt;
        let path = self.path(cook_id).with_file_name("feedback.lock");
        fs::create_dir_all(path.parent().expect("feedback lock has parent")).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
        lock.lock_exclusive().map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        let result = operation();
        let _ = lock.unlock();
        result
    }

    pub fn submit(
        &self,
        cook_id: &str,
        candidate_sha: &str,
        author: &str,
        source: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<(CookFeedback, bool)> {
        for (field, value) in [
            ("cook_id", cook_id),
            ("candidate_sha", candidate_sha),
            ("author", author),
            ("source", source),
            ("text", text),
            ("idempotency_key", idempotency_key),
        ] {
            if value.trim().is_empty() {
                return Err(Error::validation_invalid_argument(
                    format!("cook_feedback.{field}"),
                    "feedback field must not be empty",
                    None,
                    None,
                ));
            }
        }
        self.with_lock(cook_id, || {
            self.submit_locked(
                cook_id,
                candidate_sha,
                author,
                source,
                text,
                idempotency_key,
            )
        })
    }

    fn submit_locked(
        &self,
        cook_id: &str,
        candidate_sha: &str,
        author: &str,
        source: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<(CookFeedback, bool)> {
        let mut document = self.load(cook_id)?;
        if let Some(existing) = document
            .feedback
            .iter()
            .find(|item| item.idempotency_key == idempotency_key)
        {
            if existing.candidate_sha != candidate_sha
                || existing.text != text
                || existing.author != author
                || existing.source != source
            {
                return Err(Error::validation_invalid_argument(
                    "cook_feedback.idempotency_key",
                    "idempotency key is already bound to different feedback",
                    Some(idempotency_key.to_string()),
                    None,
                ));
            }
            return Ok((existing.clone(), false));
        }
        let feedback = CookFeedback {
            idempotency_key: idempotency_key.to_string(),
            cook_id: cook_id.to_string(),
            candidate_sha: candidate_sha.to_string(),
            author: author.to_string(),
            source: source.to_string(),
            text: text.to_string(),
            state: FeedbackState::Pending,
            submitted_at: Utc::now().to_rfc3339(),
            consumed_at: None,
            consumed_by_attempt_id: None,
            stale_reason: None,
            continuation_refusal: None,
        };
        document.feedback.push(feedback.clone());
        self.persist(&document)?;
        Ok((feedback, true))
    }

    pub fn list(&self, cook_id: &str) -> Result<Vec<CookFeedback>> {
        Ok(self.load(cook_id)?.feedback)
    }

    pub(crate) fn record_continuation_refusal(
        &self,
        cook_id: &str,
        key: &str,
        run_id: &str,
        reason: &str,
    ) -> Result<()> {
        self.with_lock(cook_id, || {
            let mut document = self.load(cook_id)?;
            if let Some(feedback) = document.feedback.iter_mut().find(|item| {
                item.idempotency_key == key
                    && item.state == FeedbackState::Pending
                    && item.consumed_by_attempt_id.is_none()
            }) {
                let reason = homeboy_core::redaction::redact_string(reason);
                feedback.state = FeedbackState::Stale;
                feedback.stale_reason = Some(reason.clone());
                feedback.continuation_refusal = Some(FeedbackContinuationRefusal {
                    run_id: run_id.to_owned(),
                    reason,
                    refused_at: Utc::now().to_rfc3339(),
                });
                self.persist(&document)?;
            }
            Ok(())
        })
    }

    fn pending(&self, cook_id: &str) -> Result<Vec<CookFeedback>> {
        Ok(self
            .list(cook_id)?
            .into_iter()
            .filter(|item| item.state == FeedbackState::Pending)
            .collect())
    }

    pub fn acknowledge_attempt(
        &self,
        cook_id: &str,
        prepared: &[CookFeedback],
        attempt_id: Option<&str>,
    ) -> Result<Vec<CookFeedback>> {
        if prepared.is_empty() {
            return Ok(Vec::new());
        }
        self.with_lock(cook_id, || {
            let mut document = self.load(cook_id)?;
            let now = Utc::now().to_rfc3339();
            let keys = prepared
                .iter()
                .map(|feedback| feedback.idempotency_key.as_str())
                .collect::<std::collections::HashSet<_>>();
            let mut acknowledged = Vec::new();
            for feedback in &mut document.feedback {
                if keys.contains(feedback.idempotency_key.as_str())
                    && feedback.state == FeedbackState::Pending
                {
                    feedback.state = FeedbackState::Consumed;
                    feedback.continuation_refusal = None;
                    feedback.consumed_at = Some(now.clone());
                    feedback.consumed_by_attempt_id = attempt_id.map(str::to_string);
                    acknowledged.push(feedback.clone());
                }
            }
            if !acknowledged.is_empty() {
                self.persist(&document)?;
            }
            Ok(acknowledged)
        })
    }

    /// Return findings at the Cook's terminal boundary, not at provider exit:
    /// the provider can finish while the Cook is still gating or publishing.
    pub(crate) fn settle_attempt(&self, cook_id: &str, attempt: &AgentTaskRunRecord) -> Result<()> {
        if attempt.state().is_terminal()
            && !attempt
                .cook_delivery()
                .delivery()
                .is_some_and(|delivery| delivery.published())
        {
            self.move_attempt_feedback(
                cook_id,
                &attempt.run_id,
                FeedbackState::Consumed,
                FeedbackState::Pending,
            )?;
        }
        Ok(())
    }

    /// Consume the findings `attempt_id`'s candidate carried once that
    /// candidate is published.
    pub fn acknowledge_carried(
        &self,
        cook_id: &str,
        attempt_id: &str,
    ) -> Result<Vec<CookFeedback>> {
        self.move_attempt_feedback(
            cook_id,
            attempt_id,
            FeedbackState::Pending,
            FeedbackState::Consumed,
        )
    }

    fn move_attempt_feedback(
        &self,
        cook_id: &str,
        attempt_id: &str,
        from: FeedbackState,
        to: FeedbackState,
    ) -> Result<Vec<CookFeedback>> {
        self.with_lock(cook_id, || {
            let mut document = self.load(cook_id)?;
            let consumed_at = (to == FeedbackState::Consumed).then(|| Utc::now().to_rfc3339());
            let mut moved = Vec::new();
            for feedback in &mut document.feedback {
                if feedback.state == from
                    && feedback.consumed_by_attempt_id.as_deref() == Some(attempt_id)
                {
                    feedback.state = to.clone();
                    feedback.consumed_at = consumed_at.clone();
                    moved.push(feedback.clone());
                }
            }
            if !moved.is_empty() {
                self.persist(&document)?;
            }
            Ok(moved)
        })
    }

    /// Mark a pending finding superseded by a newer operator submission while
    /// retaining it for status and evidence history.
    pub fn supersede(
        &self,
        cook_id: &str,
        idempotency_key: &str,
        replacement_key: &str,
    ) -> Result<()> {
        self.with_lock(cook_id, || {
            let mut document = self.load(cook_id)?;
            let item = document
                .feedback
                .iter_mut()
                .find(|item| item.idempotency_key == idempotency_key)
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "cook_feedback.idempotency_key",
                        "feedback finding was not found",
                        Some(idempotency_key.to_string()),
                        None,
                    )
                })?;
            if item.state == FeedbackState::Pending {
                item.state = FeedbackState::Superseded;
                item.stale_reason = Some(format!("superseded by {replacement_key}"));
                self.persist(&document)?;
            }
            Ok(())
        })
    }

    /// Retire a pending finding the operator says `candidate_sha` already
    /// satisfies. The finding stays in the ledger with who vouched for it.
    /// Replaying a resolution returns the retired finding unchanged.
    pub(crate) fn resolve(
        &self,
        cook_id: &str,
        idempotency_key: &str,
        candidate_sha: &str,
        author: &str,
    ) -> Result<CookFeedback> {
        self.with_lock(cook_id, || {
            let mut document = self.load(cook_id)?;
            let item = document
                .feedback
                .iter_mut()
                .find(|item| item.idempotency_key == idempotency_key)
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "resolve",
                        "feedback finding was not found",
                        Some(idempotency_key.to_string()),
                        None,
                    )
                })?;
            if item.state != FeedbackState::Pending {
                return Ok(item.clone());
            }
            item.state = FeedbackState::Superseded;
            item.stale_reason = Some(format!(
                "resolved by {author}: candidate `{candidate_sha}` already satisfies it"
            ));
            let resolved = item.clone();
            self.persist(&document)?;
            Ok(resolved)
        })
    }

    pub fn status_value(&self, cook_id: &str) -> Result<Value> {
        let feedback = self.list(cook_id)?;
        let lifecycle = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
            self.data_root.clone(),
        );
        let undelivered = feedback.iter().filter_map(|finding| {
            let record = lifecycle.read_record_bounded(finding.consumed_by_attempt_id.as_deref()?).ok()?;
            let FeedbackDelivery::Undelivered { run_id, diagnostic } = returned_delivery(&lifecycle, &record, finding)? else {
                return None;
            };
            Some(serde_json::json!({"idempotency_key": finding.idempotency_key, "run_id": run_id, "diagnostic": diagnostic}))
        }).collect::<Vec<_>>();
        Ok(serde_json::json!({
            "schema": "homeboy/agent-task-cook-feedback-status/v1",
            "cook_id": cook_id,
            "feedback": feedback,
            "undelivered": undelivered,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_is_durable_idempotent_and_restart_safe() {
        let root = tempfile::tempdir().expect("temp root");
        let store = CookFeedbackStore::new(root.path().to_path_buf());
        let (first, created) = store
            .submit(
                "cook-1",
                "candidate-a",
                "reviewer",
                "markdown",
                "fix it",
                "review-1",
            )
            .expect("submit");
        assert!(created);
        let (duplicate, created) = store
            .submit(
                "cook-1",
                "candidate-a",
                "reviewer",
                "markdown",
                "fix it",
                "review-1",
            )
            .expect("duplicate");
        assert!(!created);
        assert_eq!(duplicate, first);
        let (second, _) = store
            .submit(
                "cook-1",
                "candidate-b",
                "reviewer",
                "markdown",
                "new fix",
                "review-2",
            )
            .expect("second submit");
        let restarted = CookFeedbackStore::new(root.path().to_path_buf());
        let pending = restarted.pending("cook-1").expect("pending after restart");
        assert_eq!(pending, [first, second.clone()]);
        assert_eq!(
            restarted.list("cook-1").unwrap()[1].state,
            FeedbackState::Pending
        );
        let acknowledged = restarted
            .acknowledge_attempt("cook-1", &pending[1..], None)
            .expect("acknowledge provider invocation");
        assert_eq!(acknowledged[0].text, second.text);
        assert_eq!(acknowledged[0].state, FeedbackState::Consumed);
        assert_eq!(
            restarted.list("cook-1").unwrap()[0].state,
            FeedbackState::Pending
        );
        assert_eq!(
            restarted.list("cook-1").unwrap()[1].state,
            FeedbackState::Consumed
        );
    }

    #[test]
    fn pending_feedback_can_be_superseded_without_erasing_history() {
        let root = tempfile::tempdir().expect("temp root");
        let store = CookFeedbackStore::new(root.path().to_path_buf());
        store
            .submit(
                "cook-2",
                "candidate",
                "reviewer",
                "review",
                "old",
                "old-key",
            )
            .unwrap();
        store.supersede("cook-2", "old-key", "new-key").unwrap();
        assert_eq!(
            store.list("cook-2").unwrap()[0].state,
            FeedbackState::Superseded
        );
        assert!(store.pending("cook-2").unwrap().is_empty());
    }
}

/// What became of the continuation that owes one finding to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackDelivery {
    /// No continuation has received or given up on the finding yet.
    Awaiting,
    /// A provider attempt received the finding.
    Consumed,
    /// The finding was retired before any attempt received it.
    Retired(String),
    /// An attempt started after the finding and the Cook stopped without
    /// delivering it. `diagnostic` is that attempt's recorded failure.
    Undelivered { run_id: String, diagnostic: String },
    /// Admission refused without starting a successor for the finding.
    Refused(FeedbackContinuationRefusal),
}

const DELIVERY_DIAGNOSTIC_LIMIT: usize = 600;

/// Whether the finding keyed `idempotency_key` reached a provider. A finding
/// is undelivered once its consuming attempt returns it, or once an attempt
/// newer than `queued_after_run` ends without taking it.
pub fn feedback_delivery(
    cook_id: &str,
    idempotency_key: &str,
    queued_after_run: &str,
) -> Result<FeedbackDelivery> {
    let lifecycle = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let feedback = CookFeedbackStore::new(lifecycle.data_root())
        .list(cook_id)?
        .into_iter()
        .find(|item| item.idempotency_key == idempotency_key);
    let Some(feedback) = feedback else {
        return Ok(FeedbackDelivery::Retired(
            "the finding was withdrawn before a continuation received it".into(),
        ));
    };
    match feedback.state {
        FeedbackState::Consumed => return Ok(FeedbackDelivery::Consumed),
        FeedbackState::Stale | FeedbackState::Superseded => {
            return Ok(FeedbackDelivery::Retired(
                feedback
                    .stale_reason
                    .unwrap_or_else(|| format!("the finding is {:?}", feedback.state)),
            ))
        }
        FeedbackState::Pending => {}
    }
    if let Some(carrier) = feedback.consumed_by_attempt_id.as_deref() {
        let record = lifecycle.read_record_bounded(carrier)?;
        if let Some(delivery) = returned_delivery(&lifecycle, &record, &feedback) {
            return Ok(delivery);
        }
    }
    let index = lifecycle.read_cook_index(cook_id)?;
    let latest = index.latest_run_id;
    let refusal = feedback
        .continuation_refusal
        .filter(|refusal| refusal.run_id == latest);
    if refusal.is_none() && latest == queued_after_run {
        return Ok(FeedbackDelivery::Awaiting);
    }
    if let Some(refusal) = refusal
        .as_ref()
        .filter(|_| index.cancellation_fence.is_some())
    {
        return Ok(FeedbackDelivery::Refused(refusal.clone()));
    }
    let record = lifecycle.read_record_bounded(&latest)?;
    let delivery = ended_delivery(&lifecycle, &record);
    Ok(match (delivery, refusal) {
        (FeedbackDelivery::Undelivered { .. }, Some(refusal)) => FeedbackDelivery::Refused(refusal),
        (delivery, _) => delivery,
    })
}

pub(crate) fn returned_delivery(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    finding: &CookFeedback,
) -> Option<FeedbackDelivery> {
    (finding.state == FeedbackState::Pending
        && finding.consumed_by_attempt_id.as_deref() == Some(record.run_id.as_str()))
    .then(|| ended_delivery(lifecycle, record))
}

fn ended_delivery(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> FeedbackDelivery {
    if !record.state().is_terminal()
        || crate::agent_task_lifecycle::CookRunState::is_live_attempt_in_store(lifecycle, record)
    {
        return FeedbackDelivery::Awaiting;
    }
    FeedbackDelivery::Undelivered {
        diagnostic: attempt_diagnostic(record),
        run_id: record.run_id.clone(),
    }
}

/// The attempt's recorded failure, bounded for a one-line blocker.
pub(crate) fn attempt_diagnostic(record: &AgentTaskRunRecord) -> String {
    let phase = record.runner_phase();
    let outcome = record
        .cook_delivery()
        .outcome()
        .and_then(|outcome| outcome.stop_reason.as_deref());
    let recorded = [
        &phase.pre_execution_failure,
        &phase.transport_follow_up_failure,
    ]
    .into_iter()
    .flatten()
    .find_map(|failure| {
        let message = failure["message"].as_str()?;
        Some(match failure["phase"].as_str() {
            Some(phase) => format!("{phase}: {message}"),
            None => message.to_string(),
        })
    });
    let state = serde_json::to_value(record.state())
        .ok()
        .and_then(|state| state.as_str().map(str::to_string))
        .unwrap_or_else(|| "terminal".into());
    let recorded = record
        .cook_continuation_cancellation()
        .or_else(|| outcome.map(str::to_string))
        .or(recorded)
        .or_else(|| {
            record
                .controller_failure()
                .map(|failure| failure.message.clone())
        })
        .or_else(|| match &record.cook_continuation_work()?.stage {
            crate::agent_task_lifecycle::CookContinuationStage::Failed { diagnostic } => {
                Some(diagnostic.clone())
            }
            _ => None,
        })
        .or_else(|| record.cancellation_reason().map(str::to_string));
    let diagnostic = match recorded {
        Some(message) => format!("{state}: {message}"),
        None => format!("{state} with no recorded failure diagnostic"),
    };
    let diagnostic = diagnostic.split_whitespace().collect::<Vec<_>>().join(" ");
    if diagnostic.chars().count() <= DELIVERY_DIAGNOSTIC_LIMIT {
        return diagnostic;
    }
    let mut bounded = diagnostic
        .chars()
        .take(DELIVERY_DIAGNOSTIC_LIMIT - 1)
        .collect::<String>();
    bounded.push('…');
    bounded
}

/// Resolve the reviewed commit from the Cook delivery's typed candidate.
pub fn candidate_sha(record: &AgentTaskRunRecord) -> Option<String> {
    record
        .cook_delivery()
        .delivery()
        .and_then(|delivery| delivery.candidate)
        .and_then(|delivery| delivery.candidate)
        .map(|candidate| candidate.candidate_sha)
}

/// The request's projected feedback facts (`homeboy.cook_feedback`).
pub(crate) fn projected(request: &crate::agent_task::AgentTaskRequest) -> Option<&Value> {
    request
        .inputs
        .get(crate::agent_task_prompt_template::HOMEBOY_CONTEXT_INPUT_KEY)?
        .get("cook_feedback")
}

pub(crate) fn prepare_request(
    request: &mut crate::agent_task::AgentTaskRequest,
    context: &crate::agent_task_schedule::AgentTaskExecutionContext,
) -> Result<Option<(CookFeedbackStore, String, Vec<CookFeedback>)>> {
    let local = match (&context.lifecycle_store, &context.run_id) {
        (Some(lifecycle), Some(run_id)) => lifecycle
            .read_record(run_id)?
            .cook_id()
            .map(|cook_id| {
                let store = CookFeedbackStore::new(lifecycle.data_root());
                store
                    .pending(cook_id)
                    .map(|pending| (store, cook_id.to_string(), pending))
            })
            .transpose()?,
        _ => None,
    };
    // A detached engine's store holds none of the Cook's feedback; the
    // controller handed it over in the request and owns its acknowledgment.
    let handed_off = projected(request)
        .and_then(|facts| serde_json::from_value::<Vec<CookFeedback>>(facts.clone()).ok());
    let prepared = if let Some(handed_off) = handed_off {
        project(request, &handed_off);
        None
    } else if let Some((store, cook_id, pending)) = local {
        project(request, &pending);
        Some((store, cook_id, pending))
    } else {
        None
    };
    // A rework admitted for operator feedback that reaches its provider
    // without that feedback would re-run the original prompt and report a
    // rework it never did.
    let has_feedback = projected(request)
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if request.inputs["cook_loop"]["operator_feedback"] == true && !has_feedback {
        return Err(Error::validation_invalid_argument(
            "cook_feedback",
            "operator-feedback rework has no pending feedback to apply; resubmit it with `homeboy agent-task cook-feedback`",
            None,
            None,
        ));
    }
    Ok(prepared)
}

/// Hand the Cook's pending feedback to a detached dispatcher as the request's
/// feedback facts. The caller acknowledges the returned findings once the
/// handoff is accepted; a rejected handoff leaves them pending.
pub(crate) fn hand_off_for_detached_dispatch(
    plan: &mut crate::agent_task_schedule::AgentTaskPlan,
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<(CookFeedbackStore, Vec<CookFeedback>)> {
    let store = CookFeedbackStore::new(lifecycle.data_root());
    let pending = store.pending(cook_id)?;
    for request in &mut plan.tasks {
        crate::agent_task_prompt_template::merge_homeboy_facts(
            request,
            serde_json::json!({ "cook_feedback": pending }),
        );
    }
    Ok((store, pending))
}

fn project(request: &mut crate::agent_task::AgentTaskRequest, pending: &[CookFeedback]) {
    crate::agent_task_prompt_template::merge_homeboy_facts(
        request,
        serde_json::json!({ "cook_feedback": pending }),
    );
    if !pending.is_empty() {
        // Some providers see only instructions. Keep the configured template,
        // but do not require it to exist or to reference every finding.
        let original_len = request.instructions.trim_end().len();
        crate::agent_task_prompt_template::append_prompt_template(
            request,
            crate::agent_task_prompt_template::PromptPurpose::Feedback,
        );
        let rendered = &request.instructions[original_len..];
        let missing = pending
            .iter()
            .filter(|item| !rendered.contains(&item.text))
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            request
                .instructions
                .push_str("\n\nOperator feedback to address:\n\n");
            request.instructions.push_str(&missing.join("\n\n"));
        }
    }
}

/// Whether the Cook has operator feedback that still owes a provider attempt:
/// pending and not carried by the Cook's latest attempt, whose candidate owes
/// its publication instead (#19693).
pub(crate) fn has_pending(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> bool {
    let latest = crate::agent_task_service::CookRecipeStore::for_lifecycle_store(lifecycle)
        .load_recipe(cook_id)
        .ok()
        .and_then(|recipe| {
            recipe
                .attempts
                .into_iter()
                .max_by_key(|attempt| attempt.attempt)
        })
        .map(|attempt| attempt.run_id);
    let carrier = latest.as_deref().filter(|run_id| {
        lifecycle.read_record_bounded(run_id).is_ok_and(|record| {
            record.has_harvested_candidate() || candidate_sha(&record).is_some()
        })
    });
    !unconsumed(lifecycle, cook_id, carrier).is_empty()
}

/// Automatic continuation is only owed for a finding not yet handed off.
pub(crate) fn has_new_feedback(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
) -> bool {
    unconsumed(lifecycle, cook_id, None)
        .iter()
        .any(|item| item.consumed_by_attempt_id.is_none())
}

/// Find the Cook whose feedback governs the candidate of this attempt.
pub(crate) fn publication_cook(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<String>> {
    match lifecycle.read_record(run_id) {
        Ok(record) => Ok(record.cook_id().map(str::to_owned)),
        Err(error) if error.message.contains("agent-task run record not found") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Refuse to deliver a candidate that did not receive the Cook's pending feedback.
pub(crate) fn refuse_unconsumed_feedback(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    let pending = unconsumed(lifecycle, cook_id, Some(run_id));
    if pending.is_empty() {
        return Ok(());
    }
    let keys = pending
        .iter()
        .map(|feedback| format!("`{}`", feedback.idempotency_key))
        .collect::<Vec<_>>()
        .join(", ");
    Err(crate::agent_task_service::CookDeliveryBlockerCode::FeedbackUnconsumed.mark(
        Error::invalid_argument(
            "cook_feedback",
            format!("feedback {keys} not consumed by any attempt; the green candidate was kept and not published as the feedback result"),
        ),
    ))
}

/// The Cook's pending operator feedback, except the findings `carrier`
/// received: a candidate of `carrier` carries those, and publishing it
/// delivers them (#19693). Any other attempt's candidate never saw them.
pub(crate) fn unconsumed(
    lifecycle: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    carrier: Option<&str>,
) -> Vec<CookFeedback> {
    CookFeedbackStore::new(lifecycle.data_root())
        .pending(cook_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|feedback| {
            carrier.is_none() || feedback.consumed_by_attempt_id.as_deref() != carrier
        })
        .collect()
}
