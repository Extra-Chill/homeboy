//! Render the canonical attempt placement without inferring it from ownership.
use serde_json::Value;

pub(crate) fn line(run: &Value) -> String {
    let placement = &run["placement"];
    let Some(decided) = placement["decided"].as_str() else {
        return "Placement: pending (execution placement not yet decided)".into();
    };
    let requested = placement["requested"].as_str().unwrap_or("unknown");
    let reason = placement["reason"].as_str().unwrap_or("unknown");
    let ran = placement["ran"].as_str().unwrap_or("not recorded");
    format!("Placement: requested {requested}; decided {decided} ({reason}); ran: {ran}")
}
