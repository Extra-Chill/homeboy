use serde::{Deserialize, Serialize};

/// The Cook a run belongs to and which of its attempts the run is. Sealed on
/// the run record, set by its submission and changed only by a transition that
/// registers the run with its Cook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookMembership {
    pub cook_id: String,
    /// `None` until the Cook registers the run as an attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}
