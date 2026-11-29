use serde_json::Value;

use homeboy::fuzz::FuzzCampaign;

/// Visit declarations in the same shapes for presence checks and path validation.
pub(super) fn visit_metadata_refs<'a>(metadata: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    match metadata {
        Value::Object(object) => {
            if let Some(refs) = metadata.get("artifact_refs") {
                visit_refs(refs, visit);
            }
            for (key, value) in object {
                if key != "artifact_refs" {
                    visit_metadata_refs(value, visit);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                visit_metadata_refs(value, visit);
            }
        }
        _ => {}
    }
}

pub(super) fn visit_refs<'a>(value: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    match value {
        Value::Array(values) => {
            for value in values {
                visit_refs(value, visit);
            }
        }
        Value::Object(_) | Value::String(_) => visit(value),
        _ => {}
    }
}

pub(super) fn campaign_artifact_count(campaign: &FuzzCampaign, kinds: &[&str]) -> usize {
    campaign
        .artifacts
        .iter()
        .filter(|artifact| {
            kinds
                .iter()
                .any(|kind| matches_kind(&artifact.kind, kind) || matches_kind(&artifact.id, kind))
        })
        .count()
        + metadata_artifact_count(campaign.metadata.as_json(), kinds)
}

pub(super) fn metadata_artifact_count(metadata: &Value, kinds: &[&str]) -> usize {
    let mut count = 0;
    visit_metadata_refs(metadata, &mut |reference| {
        if ["kind", "role", "id", "name", "semantic_key"]
            .iter()
            .filter_map(|field| reference.get(*field).and_then(Value::as_str))
            .any(|value| kinds.iter().any(|kind| matches_kind(value, kind)))
        {
            count += 1;
        }
    });
    count
}

fn matches_kind(value: &str, kind: &str) -> bool {
    let normalize = |byte| if byte == b'-' { b'_' } else { byte };
    value.bytes().map(normalize).eq(kind.bytes().map(normalize))
}
