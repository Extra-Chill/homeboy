//! Publish the landing intent in the same transaction as the Cook delivery.

use homeboy_core::observation::WorkIntent;
use serde_json::{json, Value};

use super::CookDelivery;
use crate::agent_task_lifecycle::AgentTaskRunRecord;

pub const COOK_SHIP_INTENT_KIND: &str = "cook-ship";

pub fn cook_ship_intent(record: &AgentTaskRunRecord) -> Option<WorkIntent> {
    if !record.cook_declaration()?.ship {
        return None;
    }
    let cook_id = record.metadata["cook_id"].as_str()?;
    let delivery = CookDelivery::from_run_metadata(&record.metadata)?;
    if !delivery.published() || delivery.blocker_code().is_some() {
        return None;
    }
    let pr = delivery.pr_url()?;
    let candidate = delivery.gated_candidate_sha()?;
    // A partial publication is useful for review, but is never a ship target.
    let finalization = &record.metadata["cook_delivery"]["artifacts"]["finalization"];
    if !matches!(
        super::cook_delivery::publication_status(finalization).0,
        super::CookStatus::ReviewReady | super::CookStatus::DraftPublished
    ) {
        return None;
    }
    Some(WorkIntent {
        id: format!("{COOK_SHIP_INTENT_KIND}:{}:{candidate}", record.run_id),
        run_id: record.run_id.clone(),
        kind: COOK_SHIP_INTENT_KIND.into(),
        version: 1,
        retry: None,
        payload: json!({"cook_id": cook_id, "run_id": record.run_id, "pr": pr, "candidate": candidate}),
    })
}

/// State visible without observing GitHub or starting a worker.
pub fn cook_ship_status(record: &AgentTaskRunRecord) -> Option<Value> {
    if !record.cook_declaration()?.ship {
        return None;
    }
    let Some(intent) = cook_ship_intent(record) else {
        return Some(json!({"state": "awaiting_publication", "run_id": record.run_id}));
    };
    let mut status = intent.payload;
    status["intent_id"] = json!(intent.id);
    let event =
        record.landing_events.iter().rev().find(|event| {
            event.event["pr"] == status["pr"] && event.event["ship_intent"] == intent.id
        });
    let action = event.and_then(|event| event.event["action"].as_str());
    status["state"] = json!(match action {
        Some("merged") => "merged",
        Some("blocked") => "failed",
        Some("repair") => "repair_requested",
        Some(_) => "waiting_on_ci",
        None => "queued",
    });
    if let Some(event) = event {
        status["reason"] = event.event["detail"]["reason"].clone();
    }
    Some(status)
}
